# coding: utf-8
"""FastAPI 后端接口、逐步手操、SSE 双模搜轴、导出与 LLM 锁约束的进程内 ASGI 集成测试。"""
from __future__ import annotations

import asyncio
import json
from pathlib import Path
import tempfile
from typing import Any, Dict, List, Mapping, Optional, Tuple
import unittest
from unittest.mock import patch

from simulator.freerun.plan import MemberPlan, PlanLock, RotationPlan
import server.app as server_app
from server.app import app
from server.llm_advisor import propose_plans_via_llm
from server.log_analyzer import analyze_v2_log_text


def _asgi_request(
    method: str,
    path: str,
    json_body: Optional[Mapping[str, Any]] = None,
) -> Tuple[int, Dict[str, str], bytes]:
    """零 httpx 依赖的轻量进程内 ASGI 请求执行器。"""
    body_bytes = json.dumps(json_body, ensure_ascii=False).encode("utf-8") if json_body is not None else b""
    headers: List[Tuple[bytes, bytes]] = []
    if json_body is not None:
        headers.append((b"content-type", b"application/json"))
        headers.append((b"content-length", str(len(body_bytes)).encode("ascii")))

    scope = {
        "type": "http",
        "asgi": {"version": "3.0"},
        "http_version": "1.1",
        "method": method.upper(),
        "scheme": "http",
        "path": path,
        "raw_path": path.encode("ascii"),
        "query_string": b"",
        "headers": headers,
        "client": ("127.0.0.1", 50000),
        "server": ("127.0.0.1", 8765),
    }

    async def _run() -> Tuple[int, Dict[str, str], bytes]:
        sent_body = False
        status_code = 500
        resp_headers: Dict[str, str] = {}
        chunks: List[bytes] = []
        done_event = asyncio.Event()

        async def receive() -> Dict[str, Any]:
            nonlocal sent_body
            if not sent_body:
                sent_body = True
                return {"type": "http.request", "body": body_bytes, "more_body": False}
            await done_event.wait()
            return {"type": "http.disconnect"}

        async def send(message: Dict[str, Any]) -> None:
            nonlocal status_code
            mtype = message["type"]
            if mtype == "http.response.start":
                status_code = int(message["status"])
                for k, v in message.get("headers") or ():
                    resp_headers[k.decode("latin1").lower()] = v.decode("latin1")
            elif mtype == "http.response.body":
                chunks.append(message.get("body") or b"")
                if not message.get("more_body", False):
                    done_event.set()

        await app(scope, receive, send)
        return status_code, resp_headers, b"".join(chunks)

    return asyncio.run(_run())


def _parse_sse(raw: bytes) -> List[Tuple[str, Dict[str, Any]]]:
    text = raw.decode("utf-8")
    events: List[Tuple[str, Dict[str, Any]]] = []
    for block in text.split("\n\n"):
        block = block.strip()
        if not block:
            continue
        ev_name = "message"
        data_lines: List[str] = []
        for line in block.splitlines():
            if line.startswith("event:"):
                ev_name = line[6:].strip()
            elif line.startswith("data:"):
                data_lines.append(line[5:].strip())
        if data_lines:
            events.append((ev_name, json.loads("\n".join(data_lines))))
    return events


class TestServerAPI(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.root = Path(__file__).resolve().parent.parent
        cls.sample_name = "battle_20261207_044913.jsonl"
        cls.sample_text = (cls.root / "battle_logs" / cls.sample_name).read_text(encoding="utf-8")

    def test_health_and_samples(self) -> None:
        code, _, raw = _asgi_request("GET", "/api/health")
        self.assertEqual(code, 200)
        health = json.loads(raw.decode("utf-8"))
        self.assertEqual(health["status"], "ok")
        self.assertGreater(health["abilities_indexed"], 100)
        self.assertGreaterEqual(health["cpu_count"], 1)
        self.assertGreaterEqual(health["default_workers"], 1)

        code2, _, raw2 = _asgi_request("GET", "/api/samples")
        self.assertEqual(code2, 200)
        samples = json.loads(raw2.decode("utf-8"))["samples"]
        self.assertTrue(any(s["filename"] == self.sample_name for s in samples))

    def test_analyze_simulate_and_export(self) -> None:
        code, _, raw = _asgi_request(
            "POST",
            "/api/logs/analyze",
            {"log_text": self.sample_text, "filename": self.sample_name},
        )
        self.assertEqual(code, 200, raw.decode("utf-8", errors="ignore"))
        analyzed = json.loads(raw.decode("utf-8"))
        self.assertEqual(analyzed["meta"]["stage_id"], 30511012)
        self.assertEqual(len(analyzed["characters"]), 3)
        self.assertGreater(len(analyzed["timeline"]), 5)
        ch0 = analyzed["characters"][0]
        self.assertIn("hp", ch0["stats"])
        self.assertAlmostEqual(
            ch0["stats"]["hp"]["total"],
            ch0["stats"]["hp"]["base"] + ch0["stats"]["hp"]["bonus"],
            places=1,
        )
        self.assertIsInstance(analyzed["meta"].get("enemy_retarget_overrides"), dict)

        # 基于提取面板运行自由仿真重算
        sim_code, _, sim_raw = _asgi_request(
            "POST",
            "/api/simulate",
            {
                "stage_id": analyzed["meta"]["stage_id"],
                "pre_battle_team": analyzed["pre_battle_team"],
                "extra_maze_buff_ids": analyzed["meta"]["maze_buff_ids"],
                "technique_users": analyzed["meta"]["technique_users"],
                "team_leader": analyzed["meta"].get("team_leader"),
                "enemy_retarget_overrides": analyzed["meta"].get("enemy_retarget_overrides"),
                "plan": analyzed["inferred_plan"],
                "av_budget": 150.0,
            },
        )
        self.assertEqual(sim_code, 200, sim_raw.decode("utf-8", errors="ignore"))
        sim_data = json.loads(sim_raw.decode("utf-8"))
        self.assertGreater(sim_data["meta"]["total_damage"], 0.0)
        self.assertGreater(len(sim_data["timeline"]), 0)
        self.assertGreater(sim_data["meta"]["turn_count"], 0)
        self.assertGreater(sim_data["meta"].get("operable_count", 0), 0)
        for tl in (analyzed["timeline"], sim_data["timeline"]):
            for row in tl:
                self.assertIn("operable", row)
                if row["side"] == "ally" and (
                    row["turn_index_for_actor"] is not None or row["ult_index_for_actor"] is not None
                ):
                    self.assertTrue(row["operable"], row)
                elif row["is_enemy"] or row["side"] in ("enemy", "system"):
                    self.assertFalse(row["operable"], row)

        # 验证三格式导出接口
        export_payload = {
            "meta": sim_data["meta"],
            "team": analyzed["characters"],
            "plan": sim_data["plan"],
            "damage_by_owner": sim_data["damage_by_owner"],
            "damage_by_type": sim_data["damage_by_type"],
            "reasons": [],
            "timeline": sim_data["timeline"],
        }
        for fmt in ("json", "md", "csv"):
            ec, _, eraw = _asgi_request("POST", "/api/export", {"format": fmt, "payload": export_payload})
            self.assertEqual(ec, 200)
            edata = json.loads(eraw.decode("utf-8"))
            self.assertTrue(edata["content"])
            if fmt == "csv":
                self.assertTrue(edata["content"].startswith("\ufeffseq,av,cycle"))
            elif fmt == "md":
                self.assertIn("# 星穹排轴战报", edata["content"])

    def test_manual_step_flow_undo_prefix_and_autofinish(self) -> None:
        _, _, raw = _asgi_request("POST", "/api/logs/analyze", {"sample_file": self.sample_name})
        analyzed = json.loads(raw.decode("utf-8"))
        base_req = {
            "stage_id": analyzed["meta"]["stage_id"],
            "pre_battle_team": analyzed["pre_battle_team"],
            "extra_maze_buff_ids": analyzed["meta"]["maze_buff_ids"],
            "technique_users": analyzed["meta"]["technique_users"],
            "av_budget": 120.0,
        }

        # 1. 首次进入应在首个待决策窗口暂停
        c1, _, r1 = _asgi_request("POST", "/api/manual/step", {**base_req, "decisions": []})
        self.assertEqual(c1, 200, r1.decode("utf-8", errors="ignore"))
        d1 = json.loads(r1.decode("utf-8"))
        self.assertEqual(d1["status"], "awaiting_decision")
        prompt1 = d1["state"]["prompt"]
        self.assertIsNotNone(prompt1)

        # 2. 提交第一步决策
        if prompt1["kind"] == "ultimate_window":
            first_dec: Dict[str, Any] = {"kind": "ult", "casts": []}
        else:
            first_dec = {
                "kind": "turn",
                "actor": prompt1["actor"],
                "action": "basic",
                "target": (prompt1.get("basic_targets") or [None])[0],
            }
        c2, _, r2 = _asgi_request("POST", "/api/manual/step", {**base_req, "decisions": [first_dec]})
        self.assertEqual(c2, 200, r2.decode("utf-8", errors="ignore"))
        d2 = json.loads(r2.decode("utf-8"))
        self.assertEqual(d2["decisions_consumed"], 1)

        # 3. 从行动轴第 2 步转入手操
        c3, _, r3 = _asgi_request(
            "POST",
            "/api/manual/step",
            {
                **base_req,
                "prefix_plan": analyzed["inferred_plan"],
                "prefix_until_seq": 2,
                "decisions": [],
            },
        )
        self.assertEqual(c3, 200, r3.decode("utf-8", errors="ignore"))
        d3 = json.loads(r3.decode("utf-8"))
        self.assertEqual(d3["status"], "awaiting_decision")
        self.assertGreaterEqual(len(d3["state"]["timeline"]), 2)

        # 4. 托管余下回合直至结束
        c4, _, r4 = _asgi_request(
            "POST",
            "/api/manual/step",
            {**base_req, "decisions": [first_dec], "auto_finish": True},
        )
        self.assertEqual(c4, 200, r4.decode("utf-8", errors="ignore"))
        d4 = json.loads(r4.decode("utf-8"))
        self.assertEqual(d4["status"], "finished")
        self.assertIn("members", d4["derived_plan"])

    def test_optimize_sse_local(self) -> None:
        _, _, raw = _asgi_request("POST", "/api/logs/analyze", {"sample_file": self.sample_name})
        analyzed = json.loads(raw.decode("utf-8"))
        with tempfile.TemporaryDirectory() as tmpdir:
            cache_path = Path(tmpdir) / "last_optimized_axis.json"
            with patch.object(server_app, "LAST_OPTIMIZED_AXIS_CACHE_PATH", cache_path):
                code, headers, sse_raw = _asgi_request(
                    "POST",
                    "/api/optimize",
                    {
                        "stage_id": analyzed["meta"]["stage_id"],
                        "pre_battle_team": analyzed["pre_battle_team"],
                        "extra_maze_buff_ids": analyzed["meta"]["maze_buff_ids"],
                        "technique_users": analyzed["meta"]["technique_users"],
                        "plan": analyzed["inferred_plan"],
                        "av_budget": 110.0,
                        "mode": "local",
                        "run_sensitivity": False,
                        "search_params": {
                            "workers": 1,
                            "lanes": 1,
                            "explore_budget_per_lane": 1,
                            "pair_budget": 1,
                            "pacing_budget": 1,
                            "refine_budget": 2,
                            "max_action_idx": 3,
                        },
                    },
                )
            self.assertEqual(code, 200)
            self.assertIn("text/event-stream", headers.get("content-type", ""))
            events = _parse_sse(sse_raw)
            ev_names = [e[0] for e in events]
            self.assertIn("progress", ev_names)
            self.assertIn("result", ev_names)
            result_payload = [e[1] for e in events if e[0] == "result"][-1]
            self.assertIn("simplified_plan", result_payload)
            self.assertIn("baseline_plan", result_payload)
            self.assertIn("plan_diffs", result_payload)
            self.assertIsInstance(result_payload["plan_diffs"], list)
            self.assertIn("summary", result_payload)
            self.assertIn(result_payload["summary"]["status"], ("improved", "simplified", "unchanged"))
            self.assertTrue(result_payload["summary"]["headline"])
            self.assertTrue(result_payload["summary"]["detail"])
            self.assertIn("top_candidates", result_payload)
            self.assertGreater(len(result_payload["top_candidates"]), 0)
            self.assertGreater(result_payload["stats"]["evaluations"], 0)
            self.assertGreaterEqual(result_payload["stats"]["workers_used"], 1)
            self.assertGreaterEqual(result_payload["stats"]["elapsed_s"], 0.0)

            self.assertTrue(cache_path.is_file())
            cached = json.loads(cache_path.read_text(encoding="utf-8"))
            self.assertTrue(cached.get("saved_at"))
            self.assertEqual(cached["plan"], result_payload["simplified_plan"])
            self.assertEqual(cached["baseline_plan"], result_payload["baseline_plan"])
            self.assertEqual(cached["plan_diffs"], result_payload["plan_diffs"])
            self.assertEqual(cached["summary"], result_payload["summary"])
            self.assertEqual(cached["timeline"], result_payload["optimized"]["timeline"])

    def test_llm_advisor_respects_plan_lock(self) -> None:
        base_plan = RotationPlan(
            members=(
                MemberPlan(member="符玄", rotation="skill-every-3", actions={1: "skill", 2: "basic"}),
                MemberPlan(member="云璃", rotation="skill"),
            ),
            aim="boss",
            lock=PlanLock(actions={"符玄": 1}, ults={"云璃": 1}),
        )

        class _FakeResp:
            def raise_for_status(self) -> None:
                return None

            def json(self) -> Dict[str, Any]:
                body = {
                    "proposals": [
                        {
                            "rationale": "尝试修改全队循环并覆写第 2 动",
                            "plan": {
                                "aim": "adds",
                                "members": [
                                    {
                                        "member": "符玄",
                                        "rotation": "basic",
                                        "actions": {"1": "basic", "2": "skill"},
                                    },
                                    {
                                        "member": "云璃",
                                        "rotation": "skill-every-2",
                                        "ult_delays": {
                                            "1": {"window": "turn_end"},
                                            "2": {"window": "after_action"},
                                        },
                                    },
                                ],
                            },
                        }
                    ]
                }
                return {"choices": [{"message": {"content": json.dumps(body, ensure_ascii=False)}}]}

        with patch("server.llm_advisor.requests.post", return_value=_FakeResp()):
            plans, notes = propose_plans_via_llm(
                base_url="http://127.0.0.1:11434/v1",
                api_key="",
                model="test-model",
                stage_summary={"stage_id": 30511012},
                team_summary=[],
                timeline_excerpt=[],
                diagnostics=[],
                current_plan=base_plan,
                n_proposals=1,
            )

        self.assertEqual(len(plans), 1)
        self.assertEqual(len(notes), 1)
        fx = plans[0].get_member("符玄")
        yl = plans[0].get_member("云璃")
        assert fx is not None and yl is not None
        # 第 1 动与基础循环被锁死，第 2 动允许变异
        self.assertEqual(fx.rotation, "skill-every-3")
        self.assertEqual(fx.actions.get(1), "skill")
        self.assertEqual(fx.actions.get(2), "skill")
        # 云璃第 1 大延迟规则被锁死清除，第 2 大允许保留
        self.assertNotIn(1, yl.ult_delays)
        self.assertIn(2, yl.ult_delays)

    def test_inferred_plan_filters_aoe_and_self_targets(self) -> None:
        # 1) 合成最小 V2 日志：验证自选 / 全体 / 敌方目标不会膨胀为冗余覆写，单拐目标折叠为 default_target
        synthetic_events = [
            {
                "event": "OnSetBattleLineup",
                "data": {
                    "avatars": [
                        {"id": 1512, "name": "知更鸟•晴歌"},
                        {"id": 1413, "name": "长夜月"},
                        {"id": 1409, "name": "风堇"},
                    ],
                    "team_pre_battle": [
                        {
                            "slot": 0,
                            "uid": 1512,
                            "name": "知更鸟•晴歌",
                            "level": 80,
                            "max_hp": 5000.0,
                            "attack": 2000.0,
                            "defence": 900.0,
                            "speed": 150.0,
                            "panel_stats": {"MaxHP": 5000.0, "Attack": 2000.0, "Defence": 900.0, "Speed": 150.0},
                        },
                        {
                            "slot": 1,
                            "uid": 1413,
                            "name": "长夜月",
                            "level": 80,
                            "max_hp": 7000.0,
                            "attack": 1400.0,
                            "defence": 1000.0,
                            "speed": 120.0,
                            "panel_stats": {"MaxHP": 7000.0, "Attack": 1400.0, "Defence": 1000.0, "Speed": 120.0},
                        },
                        {
                            "slot": 2,
                            "uid": 1409,
                            "name": "风堇",
                            "level": 80,
                            "max_hp": 5000.0,
                            "attack": 1300.0,
                            "defence": 1200.0,
                            "speed": 180.0,
                            "panel_stats": {"MaxHP": 5000.0, "Attack": 1300.0, "Defence": 1200.0, "Speed": 180.0},
                        },
                    ],
                },
            },
            {
                "event": "OnBattleBegin",
                "data": {
                    "stage_id": 30326041,
                    "wave0_enemies": [{"uid": 100001, "name": "攻击性阅读物", "slot": 0}],
                },
            },
            {
                "event": "OnTurnBegin",
                "data": {"action_value": 50.0, "cycle": 0, "wave": 1, "turn_owner": {"team": "Player", "uid": 1512}},
            },
            {
                "event": "OnUseSkill",
                "data": {
                    "action_id": 10,
                    "avatar": {"team": "Player", "uid": 1512},
                    "skill": {"name": "盛夏是灵魂的乐手", "skill_config_id": 151202, "type": "BPSkill"},
                    "selected_target": {"team": "Player", "uid": 1512, "name": "知更鸟•晴歌"},
                    "targets": [{"entity_type": "Avatar", "team": "Player", "uid": 1512, "name": "知更鸟•晴歌"}],
                },
            },
            {
                "event": "OnUseSkill",
                "data": {
                    "action_id": 11,
                    "avatar": {"team": "Player", "uid": 1512},
                    "skill": {"name": "跃入这片蔚蓝狂想", "skill_config_id": 151203, "type": "Ultra"},
                    "selected_target": {"team": "Player", "uid": 1413, "name": "长夜月", "is_servant": False},
                    "targets": [
                        {"entity_type": "Avatar", "team": "Player", "uid": 1413, "name": "长夜月"},
                        {"entity_type": "Servant", "team": "Player", "uid": 1413, "name": "长夜", "is_servant": True},
                    ],
                },
            },
            {
                "event": "OnUseSkill",
                "data": {
                    "action_id": 12,
                    "avatar": {"team": "Player", "uid": 1409},
                    "skill": {"name": "爱在虹光洒落时", "skill_config_id": 140902, "type": "BPSkill"},
                    "selected_target": {"team": "Player", "uid": 1512, "name": "知更鸟•晴歌"},
                    "targets": [
                        {"entity_type": "Avatar", "team": "Player", "uid": 1512, "name": "知更鸟•晴歌"},
                        {"entity_type": "Avatar", "team": "Player", "uid": 1413, "name": "长夜月"},
                        {"entity_type": "Avatar", "team": "Player", "uid": 1409, "name": "风堇"},
                    ],
                },
            },
            {
                "event": "OnUseSkill",
                "data": {
                    "action_id": 13,
                    "avatar": {"team": "Player", "uid": 1413},
                    "skill": {"name": "迷梦照入现实", "skill_config_id": 141302, "type": "BPSkill"},
                    "selected_target": {"team": "Enemy", "uid": 100001, "name": "攻击性阅读物"},
                    "targets": [{"entity_type": "Monster", "team": "Enemy", "uid": 100001, "name": "攻击性阅读物"}],
                },
            },
        ]
        synth_text = "\n".join(json.dumps(ev, ensure_ascii=False) for ev in synthetic_events)
        analyzed = analyze_v2_log_text(synth_text, filename="synth.jsonl")
        plan_obj = RotationPlan.from_dict(analyzed["inferred_plan"])
        self.assertLessEqual(plan_obj.override_count(), 5)
        robin = plan_obj.get_member("知更鸟•晴歌")
        evernight = plan_obj.get_member("长夜月")
        hyacine = plan_obj.get_member("风堇")
        assert robin is not None and evernight is not None and hyacine is not None
        self.assertEqual(robin.default_target, "长夜月")
        self.assertEqual(robin.targets, {})
        self.assertEqual(robin.ult_targets, {})
        self.assertIsNone(evernight.default_target)
        self.assertEqual(evernight.targets, {})
        self.assertIsNone(hyacine.default_target)
        self.assertEqual(hyacine.targets, {})

        # 2) 实机日志 battle_20261130_060208.jsonl：确认目标覆写极简且风堇首次直开大不误判延大、知更鸟•晴歌首大保留延大
        real_log = self.root / "battle_logs" / "battle_20261130_060208.jsonl"
        if real_log.is_file():
            real_analyzed = analyze_v2_log_text(
                real_log.read_text(encoding="utf-8"),
                filename=real_log.name,
            )
            real_plan = RotationPlan.from_dict(real_analyzed["inferred_plan"])
            non_delay_overrides = real_plan.override_count() - sum(
                len(m.ult_delays) for m in real_plan.members
            )
            self.assertLessEqual(non_delay_overrides, 10)
            r_robin = real_plan.get_member("知更鸟•晴歌")
            r_hyacine = real_plan.get_member("风堇")
            r_cyrene = real_plan.get_member("昔涟")
            r_evernight = real_plan.get_member("长夜月")
            assert r_robin and r_hyacine and r_cyrene and r_evernight
            self.assertEqual(r_robin.default_target, "长夜月")
            self.assertEqual(r_robin.ult_targets, {})
            self.assertIn(1, r_robin.ult_delays)
            self.assertNotIn(1, r_hyacine.ult_delays)
            for mp in (r_hyacine, r_cyrene, r_evernight):
                self.assertIsNone(mp.default_target)
                self.assertEqual(mp.targets, {})
                self.assertEqual(mp.ult_targets, {})

    def test_mode_detection_across_samples_analyze_and_optimize(self) -> None:
        # 1) /api/samples 返回全部样本的玩法与默认评分模式标签
        code, _, raw = _asgi_request("GET", "/api/samples")
        self.assertEqual(code, 200)
        samples = json.loads(raw.decode("utf-8"))["samples"]
        by_name = {s["filename"]: s for s in samples}
        expected_by_file = {
            "battle_20261207_044913.jsonl": ("Peak", "anomaly_av"),
            "battle_20261114_155925.jsonl": ("MoC", "moc_cycle"),
            "battle_20261122_023749.jsonl": ("MoC", "moc_cycle"),
            "battle_20261130_060208.jsonl": ("PF", "pf_score"),
            "battle_20261124_085116.jsonl": ("AS", "as_av"),
        }
        for fname, (exp_mode, exp_scoring) in expected_by_file.items():
            if fname in by_name:
                self.assertEqual(by_name[fname].get("challenge_mode"), exp_mode)
                self.assertEqual(by_name[fname].get("scoring_mode"), exp_scoring)
                self.assertTrue(by_name[fname].get("challenge_mode_label"))
                self.assertTrue(by_name[fname].get("scoring_mode_label"))

            real_log = self.root / "battle_logs" / fname
            if real_log.is_file():
                analyzed = analyze_v2_log_text(real_log.read_text(encoding="utf-8"), filename=fname)
                self.assertEqual(analyzed["meta"].get("challenge_mode"), exp_mode)
                self.assertEqual(analyzed["meta"].get("scoring_mode"), exp_scoring)
                self.assertTrue(analyzed["meta"].get("challenge_mode_label"))
                self.assertTrue(analyzed["meta"].get("scoring_mode_label"))

        # 2) /api/optimize 支持自动匹配玩法评分模式以及显式手动覆盖
        _, _, peak_raw = _asgi_request("POST", "/api/logs/analyze", {"sample_file": "battle_20261207_044913.jsonl"})
        peak_analyzed = json.loads(peak_raw.decode("utf-8"))
        c_auto, _, sse_auto = _asgi_request(
            "POST",
            "/api/optimize",
            {
                "stage_id": peak_analyzed["meta"]["stage_id"],
                "pre_battle_team": peak_analyzed["pre_battle_team"],
                "extra_maze_buff_ids": peak_analyzed["meta"]["maze_buff_ids"],
                "technique_users": peak_analyzed["meta"]["technique_users"],
                "plan": peak_analyzed["inferred_plan"],
                "av_budget": 90.0,
                "mode": "local",
                "scoring_mode": "auto",
                "run_sensitivity": False,
                "search_params": {
                    "workers": 1,
                    "lanes": 1,
                    "explore_budget_per_lane": 1,
                    "pair_budget": 0,
                    "pacing_budget": 0,
                    "refine_budget": 2,
                },
            },
        )
        self.assertEqual(c_auto, 200)
        res_auto = [e[1] for e in _parse_sse(sse_auto) if e[0] == "result"][-1]
        self.assertEqual(res_auto.get("challenge_mode"), "Peak")
        self.assertEqual(res_auto.get("scoring_mode"), "anomaly_av")
        self.assertEqual(res_auto["baseline"]["meta"].get("scoring_mode"), "anomaly_av")

        c_ov, _, sse_ov = _asgi_request(
            "POST",
            "/api/optimize",
            {
                "stage_id": peak_analyzed["meta"]["stage_id"],
                "pre_battle_team": peak_analyzed["pre_battle_team"],
                "extra_maze_buff_ids": peak_analyzed["meta"]["maze_buff_ids"],
                "technique_users": peak_analyzed["meta"]["technique_users"],
                "plan": peak_analyzed["inferred_plan"],
                "av_budget": 90.0,
                "mode": "local",
                "scoring_mode": "moc_cycle",
                "run_sensitivity": False,
                "search_params": {
                    "workers": 1,
                    "lanes": 1,
                    "explore_budget_per_lane": 1,
                    "pair_budget": 0,
                    "pacing_budget": 0,
                    "refine_budget": 2,
                },
            },
        )
        self.assertEqual(c_ov, 200)
        res_ov = [e[1] for e in _parse_sse(sse_ov) if e[0] == "result"][-1]
        self.assertEqual(res_ov.get("challenge_mode"), "Peak")
        self.assertEqual(res_ov.get("scoring_mode"), "moc_cycle")
        self.assertEqual(res_ov["baseline"]["meta"].get("scoring_mode"), "moc_cycle")

    def test_analyze_and_simulate_populate_targets_scope_and_battlefield_state(self) -> None:
        _, _, raw = _asgi_request("POST", "/api/logs/analyze", {"sample_file": self.sample_name})
        analyzed = json.loads(raw.decode("utf-8"))
        v2_tl = analyzed["timeline"]
        self.assertGreater(len(v2_tl), 5)

        # V2 解析应直接产出 target_scope、damage_by_target、energy_changes 与 state_after
        yl_blasts = [r for r in v2_tl if r["actor"] == "云璃" and r["skill_id"] == 122102]
        self.assertGreater(len(yl_blasts), 0)
        self.assertEqual(yl_blasts[0]["target_scope"], "blast")
        self.assertGreaterEqual(len(yl_blasts[0]["targets"]), 1)
        self.assertGreater(len(yl_blasts[0]["damage_by_target"]), 0)
        self.assertIsNotNone(yl_blasts[0]["state_after"])

        # VM 仿真序列化应产出真实目标、sp_after、能量差与官方中文状态列表
        sim_code, _, sim_raw = _asgi_request(
            "POST",
            "/api/simulate",
            {
                "stage_id": analyzed["meta"]["stage_id"],
                "pre_battle_team": analyzed["pre_battle_team"],
                "extra_maze_buff_ids": analyzed["meta"]["maze_buff_ids"],
                "technique_users": analyzed["meta"]["technique_users"],
                "plan": analyzed["inferred_plan"],
                "av_budget": 120.0,
            },
        )
        self.assertEqual(sim_code, 200)
        sim_data = json.loads(sim_raw.decode("utf-8"))
        sim_tl = sim_data["timeline"]
        self.assertGreater(len(sim_tl), 0)

        fx_basics = [r for r in sim_tl if r["actor"] == "符玄" and r["skill_id"] == 120801]
        self.assertGreater(len(fx_basics), 0)
        self.assertEqual(fx_basics[0]["target_scope"], "single_enemy")
        self.assertEqual(len(fx_basics[0]["targets"]), 1)

        yl_skills = [r for r in sim_tl if r["actor"] == "云璃" and r["skill_id"] == 122102]
        if yl_skills:
            self.assertEqual(yl_skills[0]["target_scope"], "blast")
            self.assertGreaterEqual(len(yl_skills[0]["targets"]), 1)

        fx_acts = [r for r in sim_tl if r["actor"] == "符玄" and r["turn_index_for_actor"]]
        self.assertGreater(len(fx_acts), 0)
        self.assertIsInstance(fx_acts[0]["sp_after"], int)
        self.assertIsNotNone(fx_acts[0]["state_after"])
        self.assertGreaterEqual(len(fx_acts[0]["state_after"]["allies"]), 3)
        # 检查所有序列化后的 buffs 字段结构合法且 buff_count == len(buffs)
        for row in sim_tl:
            st = row.get("state_after")
            self.assertIsNotNone(st)
            for ally in st["allies"]:
                self.assertEqual(ally["buff_count"], len(ally["buffs"]))
                for b in ally["buffs"]:
                    self.assertTrue(b["name"])

    def test_inferred_plan_preserves_held_ult_delays_and_baseline_order(self) -> None:
        # 1) 合成 V2 日志：覆盖即开大 / 顺位大 / CurrentSP 快照不双计 / 延大各类窗口 (after_action, turn_end, turn_begin, after_ultimate, wave_start)
        def _pb_member(slot: int, uid: int, name: str, max_sp: float, init_sp: float) -> Dict[str, Any]:
            return {
                "slot": slot,
                "uid": uid,
                "name": name,
                "level": 80,
                "initial_sp": init_sp,
                "max_sp": max_sp,
                "max_hp": 5000.0,
                "attack": 1800.0,
                "defence": 1000.0,
                "speed": 150.0,
                "panel_stats": {
                    "MaxHP": 5000.0,
                    "Attack": 1800.0,
                    "Defence": 1000.0,
                    "Speed": 150.0,
                    "MaxSP": max_sp,
                    "CurrentSP": init_sp,
                },
            }

        pb_team = [
            _pb_member(0, 1512, "知更鸟•晴歌", 140.0, 70.0),
            _pb_member(1, 1409, "风堇", 140.0, 70.0),
            _pb_member(2, 1413, "长夜月", 240.0, 240.0),
        ]
        synth_events = [
            {
                "event": "OnSetBattleLineup",
                "data": {
                    "avatars": [
                        {"id": 1512, "name": "知更鸟•晴歌"},
                        {"id": 1409, "name": "风堇"},
                        {"id": 1413, "name": "长夜月"},
                    ],
                    "team_pre_battle": pb_team,
                },
            },
            {
                "event": "OnBattleBegin",
                "data": {
                    "stage_id": 30326041,
                    "max_cycles": 4,
                    "max_waves": 2,
                    "team": pb_team,
                    "wave0_enemies": [{"uid": 100001, "name": "攻击性阅读物", "slot": 0}],
                },
            },
            # Case A: 风堇 CurrentSP 快照 70 -> 123.75 -> Skill -> 159.58 -> 即开大（不应误标延迟）
            {
                "event": "OnTurnBegin",
                "data": {"action_value": 45.0, "cycle": 0, "wave": 1, "turn_owner": {"team": "Player", "uid": 1409}},
            },
            {
                "event": "OnStatChange",
                "data": {"entity": {"team": "Player", "uid": 1409}, "property": {"type": "CurrentSP", "value": 0.0}},
            },
            {
                "event": "OnStatChange",
                "data": {"entity": {"team": "Player", "uid": 1409}, "property": {"type": "CurrentSP", "value": 123.75}},
            },
            {
                "event": "OnUseSkill",
                "data": {
                    "action_id": 1,
                    "avatar": {"team": "Player", "uid": 1409},
                    "skill": {"name": "爱在虹光洒落时", "skill_config_id": 140902, "type": "BPSkill"},
                    "selected_target": {"team": "Player", "uid": 1409, "name": "风堇"},
                    "targets": [{"entity_type": "Avatar", "team": "Player", "uid": 1409, "name": "风堇"}],
                },
            },
            {
                "event": "OnStatChange",
                "data": {"entity": {"team": "Player", "uid": 1409}, "property": {"type": "CurrentSP", "value": 159.58}},
            },
            {
                "event": "OnStatChange",
                "data": {"entity": {"team": "Player", "uid": 1409}, "property": {"type": "CurrentSP", "value": -140.0}},
            },
            {
                "event": "OnUseSkill",
                "data": {
                    "action_id": 2,
                    "avatar": {"team": "Player", "uid": 1409},
                    "skill": {"name": "飞入晨昏的我们", "skill_config_id": 140903, "type": "Ultra"},
                    "selected_target": {"team": "Player", "uid": 1409, "name": "风堇"},
                    "targets": [{"entity_type": "Avatar", "team": "Player", "uid": 1409, "name": "风堇"}],
                },
            },
            {
                "event": "OnTurnEnd",
                "data": {"action_value": 45.0, "turn_owner": {"team": "Player", "uid": 1409}},
            },
            # Case B: 知更鸟满能但捂到长夜月第1动战技(in_turn -> after_action)后，且逆顺位等长夜月Ult #1? 先测 after_action
            {
                "event": "OnStatChange",
                "data": {"entity": {"team": "Player", "uid": 1512}, "property": {"type": "CurrentSP", "value": 141.7}},
            },
            {
                "event": "OnTurnBegin",
                "data": {"action_value": 55.0, "cycle": 0, "wave": 1, "turn_owner": {"team": "Player", "uid": 1413}},
            },
            {
                "event": "OnUseSkill",
                "data": {
                    "action_id": 3,
                    "avatar": {"team": "Player", "uid": 1413},
                    "skill": {"name": "白昼悄然离去", "skill_config_id": 141302, "type": "BPSkill"},
                    "selected_target": {"team": "Player", "uid": 1413, "name": "长夜月"},
                    "targets": [{"entity_type": "Avatar", "team": "Player", "uid": 1413, "name": "长夜月"}],
                },
            },
            {
                "event": "OnStatChange",
                "data": {"entity": {"team": "Player", "uid": 1512}, "property": {"type": "CurrentSP", "value": -140.0}},
            },
            {
                "event": "OnUseSkill",
                "data": {
                    "action_id": 4,
                    "avatar": {"team": "Player", "uid": 1512},
                    "skill": {"name": "跃入这片蔚蓝狂想", "skill_config_id": 151203, "type": "Ultra"},
                    "selected_target": {"team": "Player", "uid": 1413, "name": "长夜月", "is_servant": False},
                    "targets": [{"entity_type": "Avatar", "team": "Player", "uid": 1413, "name": "长夜月"}],
                },
            },
            {
                "event": "OnTurnEnd",
                "data": {"action_value": 55.0, "turn_owner": {"team": "Player", "uid": 1413}},
            },
            # Case C: 同 AV 顺位开大 (Slot 0 知更鸟 Ult #2 先于 Slot 1 风堇 Ult #2，均在 60.0 AV) -> 顺位大均不误加延大
            {
                "event": "OnStatChange",
                "data": {"entity": {"team": "Player", "uid": 1512}, "property": {"type": "CurrentSP", "value": 140.0}},
            },
            {
                "event": "OnStatChange",
                "data": {"entity": {"team": "Player", "uid": 1409}, "property": {"type": "CurrentSP", "value": 140.0}},
            },
            {
                "event": "OnTurnBegin",
                "data": {"action_value": 60.0, "cycle": 0, "wave": 1, "turn_owner": {"team": "Enemy", "uid": 100001}},
            },
            {
                "event": "OnStatChange",
                "data": {"entity": {"team": "Player", "uid": 1512}, "property": {"type": "CurrentSP", "value": -140.0}},
            },
            {
                "event": "OnUseSkill",
                "data": {
                    "action_id": 5,
                    "avatar": {"team": "Player", "uid": 1512},
                    "skill": {"name": "跃入这片蔚蓝狂想", "skill_config_id": 151203, "type": "Ultra"},
                    "selected_target": {"team": "Player", "uid": 1413, "name": "长夜月", "is_servant": False},
                    "targets": [{"entity_type": "Avatar", "team": "Player", "uid": 1413, "name": "长夜月"}],
                },
            },
            {
                "event": "OnStatChange",
                "data": {"entity": {"team": "Player", "uid": 1409}, "property": {"type": "CurrentSP", "value": -140.0}},
            },
            {
                "event": "OnUseSkill",
                "data": {
                    "action_id": 6,
                    "avatar": {"team": "Player", "uid": 1409},
                    "skill": {"name": "飞入晨昏的我们", "skill_config_id": 140903, "type": "Ultra"},
                    "selected_target": {"team": "Player", "uid": 1409, "name": "风堇"},
                    "targets": [{"entity_type": "Avatar", "team": "Player", "uid": 1409, "name": "风堇"}],
                },
            },
            {
                "event": "OnTurnEnd",
                "data": {"action_value": 60.0, "turn_owner": {"team": "Enemy", "uid": 100001}},
            },
            # Case D: 同 AV 逆顺位后接大 -> after_ultimate (Slot 1 风堇 Ult #3 先开, Slot 0 知更鸟 Ult #3 后开 -> 知更鸟 Ult #3 锚定 after_ultimate @ 风堇#3)
            {
                "event": "OnStatChange",
                "data": {"entity": {"team": "Player", "uid": 1409}, "property": {"type": "CurrentSP", "value": 140.0}},
            },
            {
                "event": "OnStatChange",
                "data": {"entity": {"team": "Player", "uid": 1512}, "property": {"type": "CurrentSP", "value": 140.0}},
            },
            {
                "event": "OnTurnBegin",
                "data": {"action_value": 70.0, "cycle": 0, "wave": 1, "turn_owner": {"team": "Enemy", "uid": 100001}},
            },
            {
                "event": "OnStatChange",
                "data": {"entity": {"team": "Player", "uid": 1409}, "property": {"type": "CurrentSP", "value": -140.0}},
            },
            {
                "event": "OnUseSkill",
                "data": {
                    "action_id": 7,
                    "avatar": {"team": "Player", "uid": 1409},
                    "skill": {"name": "飞入晨昏的我们", "skill_config_id": 140903, "type": "Ultra"},
                    "selected_target": {"team": "Player", "uid": 1409, "name": "风堇"},
                    "targets": [{"entity_type": "Avatar", "team": "Player", "uid": 1409, "name": "风堇"}],
                },
            },
            {
                "event": "OnStatChange",
                "data": {"entity": {"team": "Player", "uid": 1512}, "property": {"type": "CurrentSP", "value": -140.0}},
            },
            {
                "event": "OnUseSkill",
                "data": {
                    "action_id": 8,
                    "avatar": {"team": "Player", "uid": 1512},
                    "skill": {"name": "跃入这片蔚蓝狂想", "skill_config_id": 151203, "type": "Ultra"},
                    "selected_target": {"team": "Player", "uid": 1413, "name": "长夜月", "is_servant": False},
                    "targets": [{"entity_type": "Avatar", "team": "Player", "uid": 1413, "name": "长夜月"}],
                },
            },
            {
                "event": "OnTurnEnd",
                "data": {"action_value": 70.0, "turn_owner": {"team": "Enemy", "uid": 100001}},
            },
            # Case E: 风堇满能等到长夜月第2动 OnTurnEnd 之后开大 -> turn_end
            {
                "event": "OnStatChange",
                "data": {"entity": {"team": "Player", "uid": 1409}, "property": {"type": "CurrentSP", "value": 140.0}},
            },
            {
                "event": "OnTurnBegin",
                "data": {"action_value": 80.0, "cycle": 0, "wave": 1, "turn_owner": {"team": "Player", "uid": 1413}},
            },
            {
                "event": "OnUseSkill",
                "data": {
                    "action_id": 9,
                    "avatar": {"team": "Player", "uid": 1413},
                    "skill": {"name": "白昼悄然离去", "skill_config_id": 141302, "type": "BPSkill"},
                    "selected_target": {"team": "Player", "uid": 1413, "name": "长夜月"},
                    "targets": [{"entity_type": "Avatar", "team": "Player", "uid": 1413, "name": "长夜月"}],
                },
            },
            {
                "event": "OnTurnEnd",
                "data": {"action_value": 80.0, "turn_owner": {"team": "Player", "uid": 1413}},
            },
            {
                "event": "OnStatChange",
                "data": {"entity": {"team": "Player", "uid": 1409}, "property": {"type": "CurrentSP", "value": -140.0}},
            },
            {
                "event": "OnUseSkill",
                "data": {
                    "action_id": 10,
                    "avatar": {"team": "Player", "uid": 1409},
                    "skill": {"name": "飞入晨昏的我们", "skill_config_id": 140903, "type": "Ultra"},
                    "selected_target": {"team": "Player", "uid": 1409, "name": "风堇"},
                    "targets": [{"entity_type": "Avatar", "team": "Player", "uid": 1409, "name": "风堇"}],
                },
            },
            # Case F: 满能等到队友下一回合出招前 -> turn_begin
            {
                "event": "OnStatChange",
                "data": {"entity": {"team": "Player", "uid": 1512}, "property": {"type": "CurrentSP", "value": 140.0}},
            },
            {
                "event": "OnTurnBegin",
                "data": {"action_value": 90.0, "cycle": 0, "wave": 1, "turn_owner": {"team": "Player", "uid": 1409}},
            },
            {
                "event": "OnStatChange",
                "data": {"entity": {"team": "Player", "uid": 1512}, "property": {"type": "CurrentSP", "value": -140.0}},
            },
            {
                "event": "OnUseSkill",
                "data": {
                    "action_id": 11,
                    "avatar": {"team": "Player", "uid": 1512},
                    "skill": {"name": "跃入这片蔚蓝狂想", "skill_config_id": 151203, "type": "Ultra"},
                    "selected_target": {"team": "Player", "uid": 1413, "name": "长夜月", "is_servant": False},
                    "targets": [{"entity_type": "Avatar", "team": "Player", "uid": 1413, "name": "长夜月"}],
                },
            },
            # Case G: 开局已满的长夜月跨入 Wave 2 开局开大 -> wave_start(wave=2)
            {
                "event": "OnUpdateWave",
                "data": {"wave": 2},
            },
            {
                "event": "OnTurnBegin",
                "data": {"action_value": 95.0, "cycle": 0, "wave": 2, "turn_owner": {"team": "Enemy", "uid": 100001}},
            },
            {
                "event": "OnStatChange",
                "data": {"entity": {"team": "Player", "uid": 1413}, "property": {"type": "CurrentSP", "value": -240.0}},
            },
            {
                "event": "OnUseSkill",
                "data": {
                    "action_id": 12,
                    "avatar": {"team": "Player", "uid": 1413},
                    "skill": {"name": "晚安，全世界无眠", "skill_config_id": 141303, "type": "Ultra"},
                    "selected_target": {"team": "Enemy", "uid": 100001, "name": "攻击性阅读物"},
                    "targets": [{"entity_type": "Monster", "team": "Enemy", "uid": 100001, "name": "攻击性阅读物"}],
                },
            },
        ]
        synth_text = "\n".join(json.dumps(ev, ensure_ascii=False) for ev in synth_events)
        synth_analyzed = analyze_v2_log_text(synth_text, filename="synth_ult_delays.jsonl")
        synth_plan = RotationPlan.from_dict(synth_analyzed["inferred_plan"])
        s_robin = synth_plan.get_member("知更鸟•晴歌")
        s_hyacine = synth_plan.get_member("风堇")
        s_evernight = synth_plan.get_member("长夜月")
        assert s_robin and s_hyacine and s_evernight

        # Case A & C: 直开/顺位开不延大
        self.assertNotIn(1, s_hyacine.ult_delays)
        self.assertNotIn(2, s_robin.ult_delays)
        self.assertNotIn(2, s_hyacine.ult_delays)
        self.assertNotIn(3, s_hyacine.ult_delays)
        # Case B: after_action
        self.assertEqual(s_robin.ult_delays[1].window, "after_action")
        self.assertEqual(s_robin.ult_delays[1].actor, "长夜月")
        self.assertEqual(s_robin.ult_delays[1].action, 1)
        # Case D: after_ultimate (同AV逆顺位)
        self.assertEqual(s_robin.ult_delays[3].window, "after_ultimate")
        self.assertEqual(s_robin.ult_delays[3].actor, "风堇")
        self.assertEqual(s_robin.ult_delays[3].action, 3)
        # Case E: turn_end
        self.assertEqual(s_hyacine.ult_delays[4].window, "turn_end")
        self.assertEqual(s_hyacine.ult_delays[4].actor, "长夜月")
        self.assertEqual(s_hyacine.ult_delays[4].action, 2)
        # Case F: turn_begin
        self.assertEqual(s_robin.ult_delays[4].window, "turn_begin")
        self.assertEqual(s_robin.ult_delays[4].actor, "风堇")
        self.assertEqual(s_robin.ult_delays[4].action, 2)
        # Case G: wave_start
        self.assertEqual(s_evernight.ult_delays[1].window, "wave_start")
        self.assertEqual(s_evernight.ult_delays[1].wave, 2)

        # 2) 实机日志 battle_20261130_060208.jsonl：确认基线 VM 仿真忠实复现 长夜月第1动战技 -> 知更鸟•晴歌终结技
        real_log = self.root / "battle_logs" / "battle_20261130_060208.jsonl"
        if real_log.is_file():
            analyzed = analyze_v2_log_text(real_log.read_text(encoding="utf-8"), filename=real_log.name)
            r_plan = RotationPlan.from_dict(analyzed["inferred_plan"])
            r_robin = r_plan.get_member("知更鸟•晴歌")
            r_hyacine = r_plan.get_member("风堇")
            assert r_robin and r_hyacine
            self.assertNotIn(1, r_hyacine.ult_delays)
            self.assertIn(1, r_robin.ult_delays)
            self.assertEqual(r_robin.ult_delays[1].actor, "长夜月")

            sim_code, _, sim_raw = _asgi_request(
                "POST",
                "/api/simulate",
                {
                    "stage_id": analyzed["meta"]["stage_id"],
                    "pre_battle_team": analyzed["pre_battle_team"],
                    "extra_maze_buff_ids": analyzed["meta"]["maze_buff_ids"],
                    "technique_users": analyzed["meta"]["technique_users"],
                    "plan": analyzed["inferred_plan"],
                    "av_budget": 160.0,
                },
            )
            self.assertEqual(sim_code, 200, sim_raw.decode("utf-8", errors="ignore"))
            sim_tl = json.loads(sim_raw.decode("utf-8"))["timeline"]
            ever_skills = [r for r in sim_tl if r["actor"] == "长夜月" and r.get("turn_index_for_actor") == 1]
            ever_ults = [r for r in sim_tl if r["actor"] == "长夜月" and r.get("ult_index_for_actor") == 1]
            robin_ults = [r for r in sim_tl if r["actor"] == "知更鸟•晴歌" and r.get("ult_index_for_actor") == 1]
            self.assertEqual(len(ever_skills), 1)
            self.assertEqual(len(ever_ults), 1)
            self.assertEqual(len(robin_ults), 1)
            self.assertLess(ever_skills[0]["seq"], robin_ults[0]["seq"])
            self.assertLess(abs(float(robin_ults[0]["av"]) - float(ever_skills[0]["av"])), 1.0)

        # 3) 实机日志 battle_20261122_193501.jsonl（风堇后直开知更鸟大）：确认不会发生延大死锁
        early_log = self.root / "battle_logs" / "battle_20261122_193501.jsonl"
        if early_log.is_file():
            early_analyzed = analyze_v2_log_text(early_log.read_text(encoding="utf-8"), filename=early_log.name)
            sim_code2, _, sim_raw2 = _asgi_request(
                "POST",
                "/api/simulate",
                {
                    "stage_id": early_analyzed["meta"]["stage_id"],
                    "pre_battle_team": early_analyzed["pre_battle_team"],
                    "extra_maze_buff_ids": early_analyzed["meta"]["maze_buff_ids"],
                    "technique_users": early_analyzed["meta"]["technique_users"],
                    "plan": early_analyzed["inferred_plan"],
                    "av_budget": 120.0,
                },
            )
            self.assertEqual(sim_code2, 200, sim_raw2.decode("utf-8", errors="ignore"))
            sim_tl2 = json.loads(sim_raw2.decode("utf-8"))["timeline"]
            robin_ults2 = [r for r in sim_tl2 if r["actor"] == "知更鸟•晴歌" and r.get("ult_index_for_actor") == 1]
            self.assertEqual(len(robin_ults2), 1)

    def test_optimize_summary_and_endpoint_compare_directly_against_original_log(self) -> None:
        from simulator.freerun.search import SearchOutcome

        real_log_out = SearchOutcome(
            cleared=True,
            downed_count=0,
            final_av=373.85,
            final_cycle=3,
            remaining_hp_share=0.0,
            total_damage=89_034_155.0,
            hits_taken=0,
            support_skills=0,
            override_count=10,
            final_wave_av=242.86,
            moc_cycles=2,
            scoring_mode="pf_score",
        )
        faster_opt = SearchOutcome(
            cleared=True,
            downed_count=0,
            final_av=315.75,
            final_cycle=2,
            remaining_hp_share=0.0,
            total_damage=80_868_303.0,
            hits_taken=4,
            support_skills=12,
            override_count=5,
            final_wave_av=226.14,
            moc_cycles=1,
            scoring_mode="pf_score",
        )
        s_better = server_app._build_optimize_summary(
            real_log_out,
            faster_opt,
            [{"member": "大丽花", "field": "rotation"}],
            scoring_mode="pf_score",
            against_real_log=True,
        )
        self.assertEqual(s_better["status"], "improved")
        self.assertIn("原日志实录", s_better["headline"])
        self.assertAlmostEqual(s_better["av_delta"], 315.75 - 373.85, places=2)

        # 即便新轴伤害更高但 AV 更慢，直接对比实录仍应判为未超越（not_better），不可误报更优
        slower_higher_dmg = SearchOutcome(
            cleared=True,
            downed_count=0,
            final_av=395.0,
            final_cycle=3,
            remaining_hp_share=0.0,
            total_damage=95_000_000.0,
            hits_taken=4,
            support_skills=12,
            override_count=6,
            final_wave_av=264.0,
            moc_cycles=2,
            scoring_mode="pf_score",
        )
        s_worse = server_app._build_optimize_summary(
            real_log_out,
            slower_higher_dmg,
            [{"member": "大丽花", "field": "rotation"}],
            scoring_mode="pf_score",
            against_real_log=True,
        )
        self.assertEqual(s_worse["status"], "not_better")
        self.assertIn("未超越原日志实录", s_worse["headline"])

        # /api/optimize 传入 original_outcome 时，结果与缓存均直接以原日志实录为对比基准
        _, _, raw = _asgi_request("POST", "/api/logs/analyze", {"sample_file": self.sample_name})
        analyzed = json.loads(raw.decode("utf-8"))
        orig_meta = analyzed["meta"]
        with tempfile.TemporaryDirectory() as tmpdir:
            cache_path = Path(tmpdir) / "last_optimized_axis.json"
            with patch.object(server_app, "LAST_OPTIMIZED_AXIS_CACHE_PATH", cache_path):
                code, _, sse_raw = _asgi_request(
                    "POST",
                    "/api/optimize",
                    {
                        "stage_id": orig_meta["stage_id"],
                        "pre_battle_team": analyzed["pre_battle_team"],
                        "extra_maze_buff_ids": orig_meta["maze_buff_ids"],
                        "technique_users": orig_meta["technique_users"],
                        "plan": analyzed["inferred_plan"],
                        "original_outcome": {
                            "cleared": True,
                            "final_cycle": orig_meta["final_cycle"],
                            "moc_cycles": orig_meta.get("moc_cycles", orig_meta["final_cycle"]),
                            "final_av": orig_meta["final_av"],
                            "final_wave_av": orig_meta.get("final_wave_av", orig_meta["final_av"]),
                            "total_damage": orig_meta["total_damage"],
                            "downed_count": 0,
                        },
                        "av_budget": 110.0,
                        "mode": "local",
                        "run_sensitivity": False,
                        "search_params": {
                            "workers": 1,
                            "lanes": 1,
                            "explore_budget_per_lane": 1,
                            "pair_budget": 1,
                            "pacing_budget": 1,
                            "refine_budget": 2,
                            "max_action_idx": 3,
                        },
                    },
                )
            self.assertEqual(code, 200)
            events = _parse_sse(sse_raw)
            res_payload = [e[1] for e in events if e[0] == "result"][-1]
            self.assertEqual(res_payload["compare_source"], "real_log")
            self.assertAlmostEqual(res_payload["baseline_outcome"]["final_av"], round(float(orig_meta["final_av"]), 2), places=2)
            self.assertIsNotNone(res_payload["vm_baseline_outcome"])
            self.assertIn("原日志实录", res_payload["summary"]["headline"])
            cached = json.loads(cache_path.read_text(encoding="utf-8"))
            self.assertEqual(cached["compare_source"], "real_log")
            self.assertAlmostEqual(cached["baseline_outcome"]["final_av"], round(float(orig_meta["final_av"]), 2), places=2)


if __name__ == "__main__":
    unittest.main()
