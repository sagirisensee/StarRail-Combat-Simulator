# coding: utf-8
"""OpenAI 兼容接口 / 本地 Ollama 混合排轴战略顾问（严格遵循 PlanLock 前缀锁约束）。"""
from __future__ import annotations

from dataclasses import replace
import json
import re
from typing import Any, Dict, List, Mapping, Optional, Sequence, Tuple

import requests

from simulator.freerun.plan import MemberPlan, PlanLock, RotationPlan

_FENCE_RE = re.compile(r"```(?:json)?\s*([\s\S]*?)\s*```", re.IGNORECASE)


def enforce_plan_lock(proposed: RotationPlan, lock_source: RotationPlan) -> RotationPlan:
    """严格将 `proposed` 中处于 `lock_source.lock` 锁死前缀内的成员决策还原为 `lock_source`。"""
    lock: Optional[PlanLock] = lock_source.lock
    if lock is None:
        return proposed

    out_members: List[MemberPlan] = []
    for base_mp in lock_source.members:
        cand_mp = proposed.get_member(base_mp.member)
        if cand_mp is None:
            out_members.append(base_mp)
            continue

        locked_acts = lock.locked_actions(base_mp.member)
        locked_ults = lock.locked_ults(base_mp.member)

        # 只要该角色存在锁定行动，基础循环也锁定为原方案以防前缀漂移
        eff_rot = base_mp.rotation if locked_acts > 0 else cand_mp.rotation

        eff_actions: Dict[int, str] = {}
        for k, v in cand_mp.actions.items():
            if int(k) > locked_acts:
                eff_actions[int(k)] = v
        for k, v in base_mp.actions.items():
            if int(k) <= locked_acts:
                eff_actions[int(k)] = v

        eff_targets: Dict[int, str] = {}
        for k, v in cand_mp.targets.items():
            if int(k) > locked_acts:
                eff_targets[int(k)] = v
        for k, v in base_mp.targets.items():
            if int(k) <= locked_acts:
                eff_targets[int(k)] = v

        eff_ult_targets: Dict[int, str] = {}
        for k, v in cand_mp.ult_targets.items():
            if int(k) > locked_ults:
                eff_ult_targets[int(k)] = v
        for k, v in base_mp.ult_targets.items():
            if int(k) <= locked_ults:
                eff_ult_targets[int(k)] = v

        eff_ult_delays = {}
        for k, v in cand_mp.ult_delays.items():
            if int(k) > locked_ults:
                eff_ult_delays[int(k)] = v
        for k, v in base_mp.ult_delays.items():
            if int(k) <= locked_ults:
                eff_ult_delays[int(k)] = v

        out_members.append(
            MemberPlan(
                member=base_mp.member,
                rotation=eff_rot,
                actions=eff_actions,
                targets=eff_targets,
                default_target=cand_mp.default_target,
                ult_targets=eff_ult_targets,
                ult_delays=eff_ult_delays,
                auto_ult=base_mp.auto_ult if locked_ults > 0 else cand_mp.auto_ult,
            )
        )

    return replace(proposed, members=tuple(out_members), lock=lock)


def _extract_json_object(raw_text: str) -> Dict[str, Any]:
    text = str(raw_text or "").strip()
    m = _FENCE_RE.search(text)
    if m:
        text = m.group(1).strip()
    start = text.find("{")
    end = text.rfind("}")
    if start >= 0 and end > start:
        text = text[start : end + 1]
    obj = json.loads(text)
    if not isinstance(obj, dict):
        raise ValueError("LLM 返回内容不是 JSON 对象。")
    return obj


def propose_plans_via_llm(
    *,
    base_url: str,
    api_key: str,
    model: str,
    stage_summary: Mapping[str, Any],
    team_summary: Sequence[Mapping[str, Any]],
    timeline_excerpt: Sequence[Mapping[str, Any]],
    diagnostics: Sequence[str],
    current_plan: RotationPlan,
    n_proposals: int = 3,
    timeout_sec: float = 45.0,
) -> Tuple[List[RotationPlan], List[str]]:
    """请求 OpenAI 兼容接口生成候选 `RotationPlan`，验证结构并强制夹紧 `PlanLock` 前缀锁。"""
    endpoint = str(base_url or "http://127.0.0.1:11434/v1").rstrip("/")
    if not endpoint.endswith("/chat/completions"):
        endpoint = f"{endpoint}/chat/completions"

    system_prompt = (
        "你是《崩坏：星穹铁道》官方战斗 VM 排轴顾问。你会根据当前关卡表现、队伍面板、基线行动轴与诊断瓶颈，"
        "提出至多 N 套可由本地 VM 精确验证的 RotationPlan 调整假设。\n"
        "请留意 `stage_summary.challenge_mode` 与 `stage_summary.scoring_mode`：\n"
        "- 若为混沌回忆 (`moc_cycle`)：换波重置轮次 AV，可在第 1 波尾省点/攒能量并用 wave=2 锚点留大到第 2 波齐射；\n"
        "- 若为异相仲裁 (`anomaly_av`) 或末日幻影 (`as_av`)：换波不重置 AV，应直接压低全局连续总 AV，减少无效拖延；\n"
        "- 若为虚构叙事 (`pf_score`)：优先清怪进度与总伤害最大化。\n"
        "严格仅输出合法 JSON，不要输出多余说明文字，格式为：\n"
        '{"proposals":[{"rationale":"中文简述原因","plan":{"aim":"boss","members":[{"member":"角色名","rotation":"skill|basic|skill-every-2|skill-every-3|basic-every-2","actions":{"2":"basic"},"ult_delays":{"1":{"window":"turn_begin|after_action|after_ultimate|pre_turn_end|wave_start","actor":"角色名或boss"}}}]}}]}\n'
        "注意：必须保持 member 名称与输入完全一致；不得改动已被 lock 前缀锁死的前 N 动与前 M 大。"
    )

    user_payload = {
        "n_proposals": int(n_proposals),
        "stage_summary": dict(stage_summary),
        "team": [
            {
                "name": m.get("name"),
                "element": m.get("element_cn") or m.get("element"),
                "path": m.get("path_cn") or m.get("path"),
                "eidolon": m.get("eidolon"),
                "spd": (m.get("stats") or {}).get("spd", {}).get("total")
                if isinstance((m.get("stats") or {}).get("spd"), Mapping)
                else None,
            }
            for m in team_summary
        ],
        "diagnostics": list(diagnostics),
        "timeline_excerpt": list(timeline_excerpt)[:36],
        "current_plan": current_plan.to_canonical_dict(),
    }

    headers = {"Content-Type": "application/json"}
    if api_key and str(api_key).strip():
        headers["Authorization"] = f"Bearer {str(api_key).strip()}"

    body = {
        "model": str(model or "qwen2.5:14b"),
        "temperature": 0.4,
        "messages": [
            {"role": "system", "content": system_prompt},
            {"role": "user", "content": json.dumps(user_payload, ensure_ascii=False)},
        ],
    }

    resp = requests.post(endpoint, headers=headers, json=body, timeout=timeout_sec)
    resp.raise_for_status()
    data = resp.json()
    content = (
        data.get("choices", [{}])[0]
        .get("message", {})
        .get("content", "")
    )
    parsed = _extract_json_object(content)

    proposals: List[RotationPlan] = []
    notes: List[str] = []
    for item in parsed.get("proposals") or ():
        if not isinstance(item, Mapping):
            continue
        raw_plan = item.get("plan")
        if not isinstance(raw_plan, Mapping):
            continue
        try:
            cand = RotationPlan.from_dict(raw_plan)
            clamped = enforce_plan_lock(cand, current_plan)
            proposals.append(clamped)
            rationale = str(item.get("rationale") or "").strip()
            if rationale:
                notes.append(rationale)
        except Exception:
            continue

    return proposals[: max(1, int(n_proposals))], notes
