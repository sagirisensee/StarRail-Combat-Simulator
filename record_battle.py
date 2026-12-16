"""Veritas 战斗日志实时录制器 (Veritas Battle Flight Recorder).

连接 127.0.0.1:1305 (Veritas 服务端)，将每一场战斗的底层数据包完整落盘为 JSONL，
供模拟器进行 100% 精确的真值回放与对账 (Golden Trace & Replay Diff)。
"""

from __future__ import annotations

import argparse
import functools
import json
import os
import sys
import time
from datetime import datetime
from typing import Any

import socketio

print = functools.partial(print, flush=True)

if hasattr(sys.stdout, "reconfigure"):
    sys.stdout.reconfigure(encoding="utf-8")

VERITAS_URL = "http://127.0.0.1:1305"
OUTPUT_DIR = os.path.join(os.path.dirname(os.path.abspath(__file__)), "battle_logs")
os.makedirs(OUTPUT_DIR, exist_ok=True)

MAX_PRE_BATTLE_BUFFER = 5000
CONTROL_EVENTS = {"Connected", "Heartbeat", "Error"}
NOISY_CONSOLE_EVENTS = {
    "OnStatChange",
    "OnEntitySnapshot",
    "OnModifierAdd",
    "OnModifierStack",
    "OnModifierRemove",
}
VERBOSE = False

sio = socketio.Client()

current_file: str | None = None
current_fp = None
event_count = 0
in_battle = False
pre_battle_buffer: list[tuple[str, str, Any]] = []


def _now_str() -> str:
    return datetime.now().strftime("%Y-%m-%d %H:%M:%S.%f")[:-3]


def _write_jsonl_entry(event_name: str, now_str: str, data: Any) -> None:
    global event_count
    if not current_fp:
        return
    event_count += 1
    entry = {
        "index": event_count,
        "time": now_str,
        "event": event_name,
        "data": data,
    }
    current_fp.write(json.dumps(entry, ensure_ascii=False) + "\n")
    current_fp.flush()


def _close_current_file(reason: str = "") -> None:
    global current_fp, current_file, in_battle
    if current_fp:
        try:
            current_fp.flush()
            current_fp.close()
        finally:
            saved_path = current_file
            saved_count = event_count
            current_fp = None
            current_file = None
            in_battle = False
        if reason:
            print(f"✅ {reason}: {saved_path} (共 {saved_count} 条事件)")
    else:
        in_battle = False


def _fmt_entity(ent: Any, detail: Any = None) -> str:
    if isinstance(detail, dict):
        team = detail.get("team", "?")
        uid = detail.get("uid", "?")
        etype = detail.get("entity_type")
        name = detail.get("name")
        prefix = f"{team}:{uid}"
        if etype and etype not in ("Avatar", "Monster"):
            prefix = f"{prefix}[{etype}]"
        if name:
            return f"{name}({prefix})"
        return prefix
    if isinstance(ent, dict):
        team = ent.get("team", "?")
        uid = ent.get("uid", "?")
        return f"{team}:{uid}"
    return "?"


def _print_event(event_name: str, now_str: str, data: Any) -> None:
    if not VERBOSE and event_name in NOISY_CONSOLE_EVENTS:
        return

    d = data if isinstance(data, dict) else {}

    if event_name == "OnBattleBegin":
        stage_id = d.get("stage_id", "?")
        max_waves = d.get("max_waves", "?")
        max_cycles = d.get("max_cycles", "?")
        print(
            f"\n[{now_str}] ⚔️ 【战斗开始 (OnBattleBegin)】: "
            f"Stage={stage_id}, Waves={max_waves}, Cycles={max_cycles}"
        )
        pre_team = d.get("pre_battle_team")
        if isinstance(pre_team, list) and pre_team:
            print(f"[{now_str}] 📋 【战前角色面板 & 遗器套装】:")
            for member in pre_team:
                if not isinstance(member, dict):
                    continue
                m_name = member.get("name", "?")
                m_uid = member.get("uid", "?")
                hp = float(member.get("max_hp") or 0.0)
                atk = float(member.get("attack") or 0.0)
                defn = float(member.get("defence") or 0.0)
                spd = float(member.get("speed") or 0.0)
                cr = float(member.get("crit_rate") or 0.0) * 100.0
                cd = float(member.get("crit_dmg") or 0.0) * 100.0
                be = float(member.get("break_effect") or 0.0) * 100.0
                el = float(member.get("elation") or 0.0) * 100.0
                set_parts = []
                for rs in member.get("relic_sets") or ():
                    if not isinstance(rs, dict):
                        continue
                    eff_names = [
                        str(ef.get("ability_name"))
                        for ef in (rs.get("effects") or ())
                        if isinstance(ef, dict) and ef.get("ability_name")
                    ]
                    eff_tag = f"[{','.join(eff_names)}]" if eff_names else ""
                    set_parts.append(f"{rs.get('set_id')}x{rs.get('count')}{eff_tag}")
                sets_str = " + ".join(set_parts) if set_parts else "-"
                el_note = f" 欢愉={el:.1f}%" if el > 1e-6 else ""
                print(
                    f"    • {m_name}({m_uid}) HP={hp:.0f} ATK={atk:.0f} DEF={defn:.0f} "
                    f"SPD={spd:.2f} CR={cr:.1f}% CD={cd:.1f}% 击破={be:.1f}%{el_note} | 遗器: {sets_str}"
                )
    elif event_name == "OnSetBattleLineup":
        avatars = d.get("avatars", [])
        if isinstance(avatars, list):
            names = [
                f"{a.get('name', '?')}({a.get('id', '?')})"
                for a in avatars
                if isinstance(a, dict)
            ]
        else:
            names = []
        print(f"[{now_str}] 👥 【出战阵容】: {', '.join(names) if names else '-'}")
    elif event_name == "OnInitializeEnemy":
        enemy = d.get("enemy") if isinstance(d.get("enemy"), dict) else {}
        eid = enemy.get("id", "?")
        euid = enemy.get("uid", "?")
        ename = enemy.get("name", "?")
        wave = d.get("wave", "?")
        slot = d.get("slot", "?")
        print(
            f"[{now_str}] 👾 【敌方初始化】: {ename} (ID={eid}, UID={euid}, Wave={wave}, Slot={slot})"
        )
    elif event_name == "OnTurnBegin":
        av = d.get("action_value", 0.0)
        owner = _fmt_entity(d.get("turn_owner"), d.get("owner_detail"))
        try:
            av_str = f"{float(av):.2f}"
        except (TypeError, ValueError):
            av_str = str(av)
        print(f"[{now_str}] ⏳ 【回合开始 (AV={av_str})】: 行动者 -> {owner}")
    elif event_name == "OnTurnEnd":
        av = d.get("action_value")
        if av is None and isinstance(d.get("turn_info"), dict):
            av = d["turn_info"].get("action_value", 0.0)
        owner = _fmt_entity(d.get("turn_owner"), d.get("owner_detail"))
        turn_info = d.get("turn_info") if isinstance(d.get("turn_info"), dict) else {}
        tot_dmg = turn_info.get("total_damage", 0.0)
        try:
            av_str = f"{float(av or 0.0):.2f}"
            dmg_str = f"{float(tot_dmg or 0.0):,.0f}"
        except (TypeError, ValueError):
            av_str = str(av)
            dmg_str = str(tot_dmg)
        print(f"[{now_str}] ⏹️  【回合结束 (AV={av_str})】: {owner} | 回合总伤={dmg_str}")
    elif event_name == "OnUseSkill":
        caster = _fmt_entity(d.get("avatar"), d.get("caster"))
        skill = d.get("skill") if isinstance(d.get("skill"), dict) else {}
        skill_id = skill.get("skill_config_id", "?")
        skill_name = skill.get("name") or "-"
        skill_type = skill.get("type", "-")
        print(
            f"[{now_str}] 🎯 【施放技能】: {caster} -> [{skill_type}] {skill_name} (ID={skill_id})"
        )
    elif event_name == "OnDamage":
        attacker = _fmt_entity(d.get("attacker"), d.get("attacker_detail"))
        target = _fmt_entity(d.get("target"))
        dmg = d.get("damage", 0.0)
        shield_abs = d.get("shield_absorbed", 0.0) or 0.0
        dmg_type = d.get("type", "-")
        is_crit = d.get("is_crit")
        if is_crit is True:
            crit_str = "💥 [暴击]"
        elif is_crit is False:
            crit_str = "  [非暴]"
        else:
            crit_str = "  [命中]"
        try:
            dmg_str = f"{float(dmg):,.0f}"
            shield_note = f", 盾吸={float(shield_abs):,.0f}" if float(shield_abs) > 0 else ""
        except (TypeError, ValueError):
            dmg_str = str(dmg)
            shield_note = ""
        act_id = d.get("action_id")
        if act_id:
            parent_note = f"↩{d['parent_hit_id']}" if d.get("parent_hit_id") is not None else ""
            hid_prefix = f"[{act_id}.{d.get('attack_id', 0)}.{d.get('hit_id', 0)}{parent_note}] "
        else:
            hid_prefix = ""
        print(
            f"[{now_str}] {crit_str} {hid_prefix}{attacker} ➔ {target}: {dmg_str} 伤害 "
            f"(类型: {dmg_type}{shield_note})"
        )
    elif event_name == "OnStatChange":
        entity = _fmt_entity(d.get("entity"), d.get("entity_detail"))
        prop = d.get("property") if isinstance(d.get("property"), dict) else {}
        stat = prop.get("type", "?")
        val = prop.get("value", 0)
        print(f"[{now_str}] 📊 【属性变动】: {entity} {stat} -> {val}")
    elif event_name == "OnUpdateTeamFormation":
        team = d.get("team", "?")
        entities = d.get("entities", [])
        uids = [e.get("uid") for e in entities if isinstance(e, dict)] if isinstance(entities, list) else []
        print(f"[{now_str}] 🧩 【阵型更新 ({team})】: {uids}")
    elif event_name == "OnResetActionValue":
        av = d.get("action_value", 0.0)
        wave = d.get("wave", "?")
        print(f"[{now_str}] 🔄 【行动值重置】: AV={av}, Wave={wave}")
    elif event_name in ("OnModifierAdd", "OnModifierStack"):
        owner = _fmt_entity(d.get("owner"))
        mod_name = d.get("modifier_name", "?")
        layer = d.get("layer", "?")
        count = d.get("count", "?")
        life = d.get("life", "?")
        print(
            f"[{now_str}] 🏷️  [{event_name}]: {owner} <- {mod_name} "
            f"(layer={layer}, count={count}, life={life})"
        )
    elif event_name == "OnModifierRemove":
        owner = _fmt_entity(d.get("owner"))
        mod_name = d.get("modifier_name", "?")
        death_source = d.get("death_source", "?")
        print(f"[{now_str}] 🗑️  [OnModifierRemove]: {owner} -x {mod_name} ({death_source})")
    elif event_name == "OnBattleEnd":
        print(f"[{now_str}] 🏁 【战斗结束 (OnBattleEnd)】\n")
    else:
        preview = json.dumps(data, ensure_ascii=False)[:120]
        print(f"[{now_str}] ℹ️  [{event_name}]: {preview}")


@sio.event
def connect():
    print("=" * 70)
    print("🟢 成功连接至 Veritas 游戏服务端 (127.0.0.1:1305)")
    print("📡 正在实时监听星铁战斗事件总线...")
    print("=" * 70)


@sio.event
def disconnect():
    print("\n🔴 与 Veritas 服务端断开连接，等待重新连接...")
    _close_current_file("连接断开前已保存战斗日志")
    pre_battle_buffer.clear()


@sio.on("Connected")
def on_connected(data):
    version = data.get("version", "?") if isinstance(data, dict) else data
    print(f"📦 Veritas 握手成功，插件版本: {version}")


@sio.on("Error")
def on_error(data):
    msg = data.get("msg", data) if isinstance(data, dict) else data
    print(f"[{_now_str()}] ⚠️  [Veritas Error]: {msg}")


@sio.on("*")
def on_any_event(event_name: str, *args):
    global current_fp, current_file, event_count, in_battle, pre_battle_buffer

    data = args[0] if len(args) == 1 else (list(args) if args else None)
    now_str = _now_str()

    if event_name in CONTROL_EVENTS:
        if event_name != "Heartbeat":
            _print_event(event_name, now_str, data)
        return

    if event_name == "OnSetBattleLineup":
        if current_fp:
            _close_current_file("检测到新战斗入场，已收尾上一场未结束日志")
        pre_battle_buffer = [("OnSetBattleLineup", now_str, data)]
        _print_event(event_name, now_str, data)
        return

    if event_name == "OnBattleBegin":
        if current_fp:
            _close_current_file("检测到新一轮 OnBattleBegin，已收尾上一场日志")
        os.makedirs(OUTPUT_DIR, exist_ok=True)
        filename = f"battle_{datetime.now().strftime('%Y%m%d_%H%M%S')}.jsonl"
        current_file = os.path.join(OUTPUT_DIR, filename)
        current_fp = open(current_file, "w", encoding="utf-8")
        in_battle = True
        event_count = 0
        print(f"\n📂 已创建战斗日志录制文件: {current_file}")

        if pre_battle_buffer:
            if (
                pre_battle_buffer[0][0] == "OnSetBattleLineup"
                and isinstance(pre_battle_buffer[0][2], dict)
                and isinstance(data, dict)
                and isinstance(data.get("pre_battle_team"), list)
                and data["pre_battle_team"]
            ):
                pre_battle_buffer[0][2]["team_pre_battle"] = data["pre_battle_team"]
                pre_battle_buffer[0][2].pop("relics_by_avatar", None)
            buffered = pre_battle_buffer
            pre_battle_buffer = []
            for buf_event, buf_time, buf_data in buffered:
                _write_jsonl_entry(buf_event, buf_time, buf_data)
            print(f"📥 已回填开局前置事件: {len(buffered)} 条 (含阵容与 Wave 0 敌方初始化)")

        _write_jsonl_entry("OnBattleBegin", now_str, data)
        _print_event("OnBattleBegin", now_str, data)
        return

    if event_name == "OnBattleEnd":
        _print_event("OnBattleEnd", now_str, data)
        if current_fp:
            _write_jsonl_entry("OnBattleEnd", now_str, data)
            _close_current_file("战斗录制完成，已完整保存至")
        pre_battle_buffer.clear()
        return

    if current_fp:
        _write_jsonl_entry(event_name, now_str, data)
        _print_event(event_name, now_str, data)
    elif pre_battle_buffer:
        if len(pre_battle_buffer) < MAX_PRE_BATTLE_BUFFER:
            pre_battle_buffer.append((event_name, now_str, data))
        _print_event(event_name, now_str, data)


def main():
    global VERBOSE
    parser = argparse.ArgumentParser(description="Veritas 战斗日志实时录制器")
    parser.add_argument(
        "-v",
        "--verbose",
        action="store_true",
        help="在终端打印全部高频事件 (OnStatChange / OnModifierAdd / OnModifierStack / OnModifierRemove)",
    )
    args = parser.parse_args()
    VERBOSE = args.verbose

    print("📡 正在等待连接 Veritas 游戏服务端 (127.0.0.1:1305)...")
    if not VERBOSE:
        print("🔇 终端已启用精简模式 (高频属性/Modifier事件仅写盘不刷屏，加 -v/--verbose 可全量显示)")
    first_wait = True
    while True:
        try:
            if not sio.connected:
                sio.connect(VERITAS_URL, wait_timeout=3)
                print("💡 录制器已进入待命状态。请进入星铁开启任意战斗（末日、混沌、历战余响等）...")
                print("👉 按 Ctrl+C 可随时停止录制。\n")
                first_wait = True
            sio.wait()
        except KeyboardInterrupt:
            print("\n🛑 用户手动停止录制。")
            break
        except Exception:
            if first_wait:
                print("⏳ 未检测到游戏或 Veritas 服务端，正在后台持续重试等待游戏启动...")
                first_wait = False
            time.sleep(2)
        finally:
            _close_current_file("录制器退出，已保存日志")


if __name__ == "__main__":
    main()
