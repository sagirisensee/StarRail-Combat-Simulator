import React, { useEffect, useMemo, useRef, useState } from 'react';
import { Bot, Cpu, Square, Sparkles, X } from 'lucide-react';
import { streamOptimizeOnServer } from '../lib/api';
import {
  SCORING_MODE_DESCRIPTIONS,
  SCORING_MODE_LABELS,
  challengeModeLabel,
  defaultScoringModeForChallenge,
  scoringModeLabel,
} from '../lib/dict';
import { useWorkspace } from '../state/workspace';
import type { OptimizeProgressEvent, ScoringMode } from '../types';

interface OptimizerDrawerProps {
  open: boolean;
  onClose: () => void;
  onDoneSwitchToDiff: () => void;
}

type DepthPresetKey = 'fast' | 'standard' | 'deep' | 'custom';

const ALL_POLICY_TOKENS = ['E', 'EA', 'EAA', 'EAAA', 'EEA', 'AE', 'A'] as const;

const DEPTH_PRESETS: Record<Exclude<DepthPresetKey, 'custom'>, {
  label: string;
  desc: string;
  policies: string[];
  beamSeeds: number;
  beamWidth: number;
  maxWindows: number;
}> = {
  fast: {
    label: '快速',
    desc: '约 1 分钟 · 81 轮转 + 全程大招时机 (Beam 4)',
    policies: ['E', 'EA', 'A'],
    beamSeeds: 1,
    beamWidth: 4,
    maxWindows: 48,
  },
  standard: {
    label: '标准（推荐）',
    desc: '约 2 分钟 · 256 轮转 + 全程大招时机 (Beam 6)',
    policies: ['E', 'EA', 'EAA', 'A'],
    beamSeeds: 1,
    beamWidth: 6,
    maxWindows: 56,
  },
  deep: {
    label: '深度',
    desc: '约 3–4 分钟 · 256 轮转 + 双起点深度 Beam 8',
    policies: ['E', 'EA', 'EAA', 'A'],
    beamSeeds: 2,
    beamWidth: 8,
    maxWindows: 64,
  },
};

export const OptimizerDrawer: React.FC<OptimizerDrawerProps> = ({ open, onClose, onDoneSwitchToDiff }) => {
  const {
    apiBaseUrl,
    backendOk,
    cpuCount,
    defaultWorkers,
    session,
    plan,
    activeTimeline,
    setOptimizeResult,
    capturePreOptimizeAxis,
  } = useWorkspace();

  const { maxObservedTurn, maxObservedUlt } = useMemo(() => {
    let maxT = 0;
    let maxU = 0;
    for (const act of activeTimeline) {
      if (act.turn_index_for_actor && act.turn_index_for_actor > maxT) {
        maxT = act.turn_index_for_actor;
      }
      if (act.ult_index_for_actor && act.ult_index_for_actor > maxU) {
        maxU = act.ult_index_for_actor;
      }
    }
    return { maxObservedTurn: maxT, maxObservedUlt: maxU };
  }, [activeTimeline]);

  const maxAllowedWorkers = Math.max(1, cpuCount || 16);

  const cpuTiers = useMemo(() => {
    const c = Math.max(1, cpuCount || 8);
    const raw = [
      { key: 'light', label: '轻负载', workers: Math.max(1, Math.floor(c / 4)), desc: '约 1/4 核 · 不影响前台使用' },
      { key: 'medium', label: '半核', workers: Math.max(1, Math.floor(c / 2)), desc: '约 1/2 核 · 温度与速度折中' },
      { key: 'balanced', label: '均衡（推荐）', workers: Math.max(1, Math.min(c, Math.round((c * 3) / 4))), desc: '约 3/4 核 · 速度与流畅兼顾' },
      { key: 'full', label: '全速拉满', workers: c, desc: '满核 · 最快出轴' },
    ];
    const seen = new Set<number>();
    return raw
      .filter((t) => {
        if (seen.has(t.workers)) return false;
        seen.add(t.workers);
        return true;
      })
      .map((t) => ({ ...t, desc: `${t.workers} 线程 · ${t.desc}` }));
  }, [cpuCount]);

  const recommendedPreset: Exclude<DepthPresetKey, 'custom'> =
    cpuCount > 0 && cpuCount <= 4 ? 'fast' : 'standard';

  const [mode, setMode] = useState<'local' | 'hybrid_llm'>('local');
  const [scoringMode, setScoringMode] = useState<ScoringMode | 'auto'>('auto');
  const [preset, setPreset] = useState<DepthPresetKey>(recommendedPreset);
  const [presetTouched, setPresetTouched] = useState(false);
  const [workers, setWorkers] = useState<number>(() => Math.max(1, Math.min(maxAllowedWorkers, defaultWorkers || 8)));
  const [workersTouched, setWorkersTouched] = useState(false);
  const [policies, setPolicies] = useState<string[]>(DEPTH_PRESETS[recommendedPreset].policies);
  const [beamSeeds, setBeamSeeds] = useState(DEPTH_PRESETS[recommendedPreset].beamSeeds);
  const [beamWidth, setBeamWidth] = useState(DEPTH_PRESETS[recommendedPreset].beamWidth);
  const [maxWindows, setMaxWindows] = useState(DEPTH_PRESETS[recommendedPreset].maxWindows);
  const [maxActionIdx, setMaxActionIdx] = useState(14);
  const [maxUltIdx, setMaxUltIdx] = useState(8);
  const [runSensitivity, setRunSensitivity] = useState(true);

  useEffect(() => {
    if (!open) return;
    setMaxActionIdx(Math.min(24, Math.max(6, maxObservedTurn)));
    setMaxUltIdx(Math.min(14, Math.max(3, maxObservedUlt)));
    if (!workersTouched) {
      setWorkers(Math.max(1, Math.min(maxAllowedWorkers, defaultWorkers || 8)));
    }
    if (!presetTouched && cpuCount > 0) {
      const p = DEPTH_PRESETS[recommendedPreset];
      setPreset(recommendedPreset);
      setPolicies([...p.policies]);
      setBeamSeeds(p.beamSeeds);
      setBeamWidth(p.beamWidth);
      setMaxWindows(p.maxWindows);
    }
  }, [open, maxObservedTurn, maxObservedUlt, defaultWorkers, maxAllowedWorkers, workersTouched, presetTouched, cpuCount, recommendedPreset]);

  useEffect(() => {
    setScoringMode('auto');
  }, [session?.meta.stage_id]);

  const applyPreset = (key: Exclude<DepthPresetKey, 'custom'>) => {
    const p = DEPTH_PRESETS[key];
    setPresetTouched(true);
    setPreset(key);
    setPolicies([...p.policies]);
    setBeamSeeds(p.beamSeeds);
    setBeamWidth(p.beamWidth);
    setMaxWindows(p.maxWindows);
  };

  const togglePolicy = (tok: string) => {
    setPreset('custom');
    setPolicies((prev) => {
      if (prev.includes(tok)) {
        if (prev.length <= 1) return prev;
        return prev.filter((x) => x !== tok);
      }
      return [...prev, tok];
    });
  };

  const teamSize = Math.max(1, session?.characters.length || 4);
  const totalCombos = Math.pow(Math.max(1, policies.length), teamSize);

  const [llmBaseUrl, setLlmBaseUrl] = useState('http://127.0.0.1:11434/v1');
  const [llmModel, setLlmModel] = useState('qwen2.5:14b');
  const [llmApiKey, setLlmApiKey] = useState('');

  const [running, setRunning] = useState(false);
  const [progress, setProgress] = useState(0);
  const [logs, setLogs] = useState<string[]>([]);
  const [errMsg, setErrMsg] = useState<string | null>(null);
  const [latestBest, setLatestBest] = useState<OptimizeProgressEvent['best'] | null>(null);
  const [latestStats, setLatestStats] = useState<{
    evaluations?: number;
    cache_hits?: number;
    early_stops?: number;
    workers_used?: number;
    elapsed_s?: number;
  } | null>(null);

  const abortRef = useRef<AbortController | null>(null);

  if (!open || !session || !plan) return null;

  const detectedChallengeMode = session.meta.challenge_mode ?? 'Other';
  const detectedChallengeLabel = session.meta.challenge_mode_label ?? challengeModeLabel(detectedChallengeMode);
  const detectedScoringMode = (
    session.meta.scoring_mode ?? defaultScoringModeForChallenge(detectedChallengeMode)
  ) as ScoringMode;
  const detectedScoringLabel = session.meta.scoring_mode_label ?? scoringModeLabel(detectedScoringMode);
  const activeScoringMode: ScoringMode = scoringMode === 'auto' ? detectedScoringMode : scoringMode;

  const handleStart = async () => {
    if (!backendOk || !session.pre_battle_team.length) {
      setErrMsg('请先连接本地 Python FastAPI VM 引擎并导入包含战前面板的 V2 日志。');
      return;
    }

    const ctrl = new AbortController();
    abortRef.current = ctrl;
    capturePreOptimizeAxis();
    setRunning(true);
    setProgress(0.02);
    setLogs([`已启动官方 VM 多进程搜轴任务（并发 ${workers} 进程）...`]);
    setErrMsg(null);
    setLatestBest(null);
    setLatestStats(null);

    try {
      await streamOptimizeOnServer(
        apiBaseUrl,
        {
          stage_id: session.meta.stage_id,
          pre_battle_team: session.pre_battle_team,
          extra_maze_buff_ids: session.meta.extra_maze_buff_ids ?? session.meta.maze_buff_ids ?? [],
          technique_users: session.meta.technique_users,
          entry_element: session.meta.entry_element ?? undefined,
          entry_toughness: session.meta.entry_toughness,
          team_leader: session.meta.team_leader ?? undefined,
          enemy_retarget_overrides: session.meta.enemy_retarget_overrides,
          plan,
          original_outcome:
            session.source_kind !== 'vm'
              ? {
                  cleared: session.meta.cleared ?? true,
                  final_cycle: session.meta.final_cycle,
                  moc_cycles: session.meta.moc_cycles ?? session.meta.final_cycle,
                  final_av: session.meta.final_av,
                  final_wave_av: session.meta.final_wave_av,
                  wave_avs: session.meta.wave_avs,
                  total_damage: session.meta.total_damage,
                  downed_count: session.meta.downed_count ?? 0,
                  remaining_hp_share: session.meta.remaining_hp_share,
                  hits_taken: session.meta.hits_taken,
                  support_skills: session.meta.support_skills,
                }
              : undefined,
          av_budget: Math.max(450, (session.meta.final_av || 300) + 120),
          mode,
          scoring_mode: scoringMode,
          run_sensitivity: runSensitivity,
          team_summary: session.characters,
          search_params: {
            workers,
            policies,
            beam_seeds: beamSeeds,
            beam_width: beamWidth,
            max_windows: maxWindows,
            max_action_idx: maxActionIdx,
            max_ult_idx: maxUltIdx,
          },
          llm_config:
            mode === 'hybrid_llm'
              ? {
                  base_url: llmBaseUrl,
                  model: llmModel,
                  api_key: llmApiKey,
                  n_proposals: 3,
                }
              : undefined,
        },
        {
          onProgress: (ev) => {
            setProgress(ev.progress);
            if (ev.best) setLatestBest(ev.best);
            if (
              ev.evaluations !== undefined ||
              ev.workers_used !== undefined ||
              ev.elapsed_s !== undefined
            ) {
              setLatestStats({
                evaluations: ev.evaluations,
                cache_hits: ev.cache_hits,
                early_stops: ev.early_stops,
                workers_used: ev.workers_used,
                elapsed_s: ev.elapsed_s,
              });
            }
            setLogs((prev) => [...prev.slice(-14), `[${ev.phase}] ${ev.message}`]);
          },
          onResult: (res) => {
            setOptimizeResult(res);
            setProgress(1);
            setLogs((prev) => [...prev.slice(-14), '搜轴与极简裁剪完成，已切换至新轴！']);
            setRunning(false);
            onDoneSwitchToDiff();
            onClose();
          },
          onError: (msg) => {
            setErrMsg(msg);
            setRunning(false);
          },
        },
        ctrl.signal,
      );
    } catch (err) {
      if ((err as Error).name !== 'AbortError') {
        setErrMsg((err as Error).message || '搜轴失败');
      } else {
        setLogs((prev) => [...prev, '已取消搜轴。']);
      }
      setRunning(false);
    } finally {
      abortRef.current = null;
    }
  };

  const handleCancel = () => {
    abortRef.current?.abort();
  };

  return (
    <div className="ax-modal-backdrop" onClick={() => !running && onClose()}>
      <div className="ax-modal" onClick={(e) => e.stopPropagation()}>
        <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center' }}>
          <div style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
            <Sparkles size={18} color="var(--ax-rose)" />
            <strong style={{ fontSize: 16 }}>双模自动搜轴优化（官方 VM 零幻觉验算）</strong>
          </div>
          <button type="button" className="ax-btn is-ghost is-sm" disabled={running} onClick={onClose}>
            <X size={16} />
          </button>
        </div>

        {/* 模式切换 */}
        <div style={{ display: 'grid', gridTemplateColumns: '1fr 1fr', gap: 10 }}>
          <button
            type="button"
            className="ax-sample-item"
            style={{
              borderColor: mode === 'local' ? 'var(--ax-rose)' : undefined,
              background: mode === 'local' ? 'var(--ax-rose-soft)' : undefined,
            }}
            onClick={() => setMode('local')}
          >
            <div style={{ display: 'flex', alignItems: 'center', gap: 6, fontWeight: 700 }}>
              <Cpu size={15} /> 模式 A · 纯 Rust 多核搜轴
            </div>
            <span style={{ fontSize: 12, color: 'var(--ax-ink-muted)' }}>
              全队轮转网格并行搜索 + 防死锁状态克隆终结技 Beam Search，完全离线免费。
            </span>
          </button>

          <button
            type="button"
            className="ax-sample-item"
            style={{
              borderColor: mode === 'hybrid_llm' ? 'var(--ax-brand)' : undefined,
              background: mode === 'hybrid_llm' ? 'var(--ax-brand-soft)' : undefined,
            }}
            onClick={() => setMode('hybrid_llm')}
          >
            <div style={{ display: 'flex', alignItems: 'center', gap: 6, fontWeight: 700 }}>
              <Bot size={15} /> 模式 B · 本地 VM + LLM 混合优化
            </div>
            <span style={{ fontSize: 12, color: 'var(--ax-ink-muted)' }}>
              大模型基于诊断提出战略候选（受 PlanLock 锁约束），交由 VM 实跑精炼。
            </span>
          </button>
        </div>

        {/* 评分模式（自动识别玩法） */}
        <div
          style={{
            padding: '10px 12px',
            borderRadius: 12,
            background: 'var(--ax-surface-soft)',
            border: '1px solid var(--ax-line)',
            display: 'grid',
            gap: 8,
          }}
        >
          <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 8, flexWrap: 'wrap' }}>
            <strong style={{ fontSize: 12.5 }}>评分模式（自动识别玩法）</strong>
            <span className="ax-badge is-brand" style={{ fontSize: 11.5 }}>
              已识别：{detectedChallengeLabel} → 默认「{detectedScoringLabel}」
            </span>
          </div>
          <div style={{ display: 'flex', gap: 6, flexWrap: 'wrap' }}>
            <button
              type="button"
              disabled={running}
              className={`ax-btn is-sm ${scoringMode === 'auto' ? 'is-primary' : ''}`}
              onClick={() => setScoringMode('auto')}
            >
              自动 (推荐 · {detectedScoringLabel})
            </button>
            {(['moc_cycle', 'anomaly_av', 'as_av', 'pf_score'] as const).map((sm) => (
              <button
                key={sm}
                type="button"
                disabled={running}
                className={`ax-btn is-sm ${scoringMode === sm ? 'is-primary' : ''}`}
                onClick={() => setScoringMode(sm)}
                title={SCORING_MODE_DESCRIPTIONS[sm]}
              >
                {SCORING_MODE_LABELS[sm]}
              </button>
            ))}
          </div>
          <div style={{ fontSize: 11.5, color: 'var(--ax-ink-muted)' }}>
            {SCORING_MODE_DESCRIPTIONS[activeScoringMode]}
          </div>
        </div>

        {/* CPU 并发档位（按本机核数自动生成） */}
        <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 8, flexWrap: 'wrap' }}>
          <div style={{ display: 'flex', alignItems: 'center', gap: 6, flexWrap: 'wrap' }}>
            <span style={{ fontSize: 12, color: 'var(--ax-ink-muted)', fontWeight: 600 }}>
              CPU 并发（本机 {cpuCount || '?'} 核）:
            </span>
            {cpuTiers.map((t) => {
              const active = workers === t.workers;
              return (
                <button
                  key={t.key}
                  type="button"
                  disabled={running}
                  className={`ax-btn is-sm ${active ? 'is-primary' : ''}`}
                  onClick={() => {
                    setWorkersTouched(true);
                    setWorkers(t.workers);
                  }}
                  title={t.desc}
                >
                  {t.label} ({t.workers} 线程)
                </button>
              );
            })}
          </div>
          <span style={{ fontSize: 11.5, color: 'var(--ax-ink-muted)' }}>
            {cpuTiers.find((t) => t.workers === workers)?.desc ?? `自定义 ${workers} 线程`}
          </span>
        </div>

        {/* 一键搜轴档位 */}
        <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 8, flexWrap: 'wrap' }}>
          <div style={{ display: 'flex', alignItems: 'center', gap: 6, flexWrap: 'wrap' }}>
            <span style={{ fontSize: 12, color: 'var(--ax-ink-muted)', fontWeight: 600 }}>搜轴档位:</span>
            {(['fast', 'standard', 'deep'] as const).map((k) => {
              const p = DEPTH_PRESETS[k];
              const active = preset === k;
              return (
                <button
                  key={k}
                  type="button"
                  disabled={running}
                  className={`ax-btn is-sm ${active ? 'is-primary' : ''}`}
                  onClick={() => applyPreset(k)}
                  title={p.desc}
                >
                  {p.label}
                </button>
              );
            })}
          </div>
          <span style={{ fontSize: 11.5, color: 'var(--ax-ink-muted)' }}>
            {cpuCount ? `已按本机 ${cpuCount} 核自动匹配并发 · ` : ''}
            {preset !== 'custom' ? DEPTH_PRESETS[preset].desc : `自定义 · ${totalCombos.toLocaleString()} 轮转 · Beam ${beamWidth}`}
          </span>
        </div>

        {/* 高级参数默认折叠，一键搜轴无需关心 */}
        <details
          style={{
            padding: '8px 12px',
            borderRadius: 10,
            background: 'var(--ax-surface-soft)',
            border: '1px solid var(--ax-line)',
          }}
        >
          <summary style={{ cursor: 'pointer', fontSize: 12, color: 'var(--ax-ink-muted)', fontWeight: 600 }}>
            高级参数（一般无需修改 · CPU {cpuCount || '?'} 核 / 并发 {workers} / {totalCombos.toLocaleString()} 轮转）
          </summary>
          <div style={{ display: 'grid', gap: 10, marginTop: 10 }}>
            <div style={{ display: 'flex', alignItems: 'center', gap: 6, flexWrap: 'wrap' }}>
              <span style={{ fontSize: 12, color: 'var(--ax-ink-muted)', fontWeight: 600 }}>轮转策略池:</span>
              {ALL_POLICY_TOKENS.map((tok) => {
                const on = policies.includes(tok);
                return (
                  <button
                    key={tok}
                    type="button"
                    disabled={running}
                    className={`ax-btn is-sm ${on ? 'is-primary' : ''}`}
                    onClick={() => togglePolicy(tok)}
                  >
                    {tok}
                  </button>
                );
              })}
            </div>

            <div style={{ display: 'grid', gridTemplateColumns: 'repeat(auto-fit, minmax(128px, 1fr))', gap: 10 }}>
              <label style={{ display: 'grid', gap: 4, fontSize: 12 }}>
                <span>并发线程 (Workers)</span>
                <input
                  type="number"
                  className="ax-input"
                  min={1}
                  max={maxAllowedWorkers}
                  value={workers}
                  onChange={(e) => {
                    setWorkersTouched(true);
                    setWorkers(Math.max(1, Math.min(maxAllowedWorkers, Number(e.target.value) || 1)));
                  }}
                />
              </label>
              <label style={{ display: 'grid', gap: 4, fontSize: 12 }}>
                <span>Beam 种子数 (Top-K)</span>
                <input
                  type="number"
                  className="ax-input"
                  min={1}
                  max={16}
                  value={beamSeeds}
                  onChange={(e) => {
                    setPreset('custom');
                    setBeamSeeds(Math.max(1, Math.min(16, Number(e.target.value) || 1)));
                  }}
                />
              </label>
              <label style={{ display: 'grid', gap: 4, fontSize: 12 }}>
                <span>Beam 宽度 (Width)</span>
                <input
                  type="number"
                  className="ax-input"
                  min={1}
                  max={32}
                  value={beamWidth}
                  onChange={(e) => {
                    setPreset('custom');
                    setBeamWidth(Math.max(1, Math.min(32, Number(e.target.value) || 4)));
                  }}
                />
              </label>
              <label style={{ display: 'grid', gap: 4, fontSize: 12 }}>
                <span>大招窗口数 (Windows)</span>
                <input
                  type="number"
                  className="ax-input"
                  min={4}
                  max={64}
                  value={maxWindows}
                  onChange={(e) => {
                    setPreset('custom');
                    setMaxWindows(Math.max(4, Math.min(64, Number(e.target.value) || 16)));
                  }}
                />
              </label>
              <label style={{ display: 'grid', gap: 4, fontSize: 12 }}>
                <span>最大变异动次</span>
                <input
                  type="number"
                  className="ax-input"
                  min={2}
                  max={24}
                  value={maxActionIdx}
                  onChange={(e) => setMaxActionIdx(Math.max(2, Math.min(24, Number(e.target.value) || 6)))}
                />
              </label>
              <label style={{ display: 'grid', gap: 4, fontSize: 12 }}>
                <span>最大终结技次</span>
                <input
                  type="number"
                  className="ax-input"
                  min={1}
                  max={14}
                  value={maxUltIdx}
                  onChange={(e) => setMaxUltIdx(Math.max(1, Math.min(14, Number(e.target.value) || 4)))}
                />
              </label>
            </div>
          </div>
        </details>

        {mode === 'hybrid_llm' && (
          <div
            style={{
              padding: 12,
              borderRadius: 12,
              background: 'var(--ax-surface-soft)',
              border: '1px solid var(--ax-line)',
              display: 'grid',
              gap: 10,
            }}
          >
            <div style={{ display: 'flex', gap: 6, flexWrap: 'wrap' }}>
              <button
                type="button"
                className="ax-btn is-sm"
                onClick={() => {
                  setLlmBaseUrl('http://127.0.0.1:11434/v1');
                  setLlmModel('qwen2.5:14b');
                  setLlmApiKey('');
                }}
              >
                本地 Ollama 预设
              </button>
              <button
                type="button"
                className="ax-btn is-sm"
                onClick={() => {
                  setLlmBaseUrl('https://api.deepseek.com/v1');
                  setLlmModel('deepseek-chat');
                }}
              >
                DeepSeek 预设
              </button>
            </div>
            <div style={{ display: 'grid', gridTemplateColumns: '1.4fr 1fr 1fr', gap: 8 }}>
              <label style={{ display: 'grid', gap: 4, fontSize: 12 }}>
                <span>OpenAI 兼容 Base URL</span>
                <input className="ax-input" value={llmBaseUrl} onChange={(e) => setLlmBaseUrl(e.target.value)} />
              </label>
              <label style={{ display: 'grid', gap: 4, fontSize: 12 }}>
                <span>模型名</span>
                <input className="ax-input" value={llmModel} onChange={(e) => setLlmModel(e.target.value)} />
              </label>
              <label style={{ display: 'grid', gap: 4, fontSize: 12 }}>
                <span>API Key (本地可留空)</span>
                <input
                  type="password"
                  className="ax-input"
                  value={llmApiKey}
                  onChange={(e) => setLlmApiKey(e.target.value)}
                />
              </label>
            </div>
          </div>
        )}

        <label style={{ display: 'flex', alignItems: 'center', gap: 8, fontSize: 13 }}>
          <input
            type="checkbox"
            checked={runSensitivity}
            onChange={(e) => setRunSensitivity(e.target.checked)}
          />
          搜轴完成后附带「受击目标敏感度风险评估」
        </label>

        {plan.lock && (Object.keys(plan.lock.actions ?? {}).length > 0 || Object.keys(plan.lock.ults ?? {}).length > 0) && (
          <div className="ax-badge is-brand">
            已激活 PlanLock 前缀锁：优化过程将严格保护已锁定的前序行动与终结技不被修改
          </div>
        )}

        {(running || logs.length > 0) && (
          <div style={{ display: 'flex', flexDirection: 'column', gap: 8 }}>
            <div className="ax-bar-track" style={{ height: 10 }}>
              <div className="ax-bar-fill" style={{ width: `${Math.round(progress * 100)}%` }} />
            </div>
            {latestBest && (
              <div style={{ display: 'flex', flexDirection: 'column', gap: 3 }}>
                <div style={{ fontSize: 12.5, fontWeight: 700, color: 'var(--ax-teal)' }}>
                  当前最优：
                  {latestBest.cleared ? (
                    activeScoringMode === 'moc_cycle' ? (
                      <>
                        通关 · 混沌 {latestBest.moc_cycles ?? latestBest.final_cycle}T · 末波{' '}
                        {(latestBest.final_wave_av ?? latestBest.final_av).toFixed(2)} AV（累计{' '}
                        {latestBest.final_av.toFixed(2)} AV）
                      </>
                    ) : (
                      <>
                        通关 · {latestBest.final_cycle}T / {latestBest.final_av.toFixed(2)} AV
                      </>
                    )
                  ) : (
                    <>
                      未通 · {latestBest.final_cycle}T / {latestBest.final_av.toFixed(2)} AV
                      {latestBest.remaining_hp_share !== undefined
                        ? ` · 敌方残血 ${(latestBest.remaining_hp_share * 100).toFixed(1)}%`
                        : ''}
                    </>
                  )}
                  {(latestBest.downed_count ?? 0) > 0
                    ? latestBest.cleared
                      ? ` (减员 ${latestBest.downed_count} 人)`
                      : ` · 减员 ${latestBest.downed_count} 人`
                    : ''}
                  {' '}· 总伤 {Math.round(latestBest.total_damage).toLocaleString()} · 覆写 {latestBest.override_count}
                </div>
                {!latestBest.cleared && (
                  <div style={{ fontSize: 11.5, color: 'var(--ax-ink-muted)' }}>
                    未通关阶段优先降低减员与敌方残血，活得更久/打得更深时 AV 增加属正常现象；通关后再开始压缩 AV。
                  </div>
                )}
              </div>
            )}
            {latestStats && (
              <div style={{ fontSize: 11.5, color: 'var(--ax-ink-muted)', fontFamily: 'var(--ax-mono)' }}>
                并发进程={latestStats.workers_used ?? workers} · 已测 {latestStats.evaluations ?? 0} 局 · 缓存命中{' '}
                {latestStats.cache_hits ?? 0} · 早停 {latestStats.early_stops ?? 0} · 耗时 {(latestStats.elapsed_s ?? 0).toFixed(1)}s
                {latestStats.elapsed_s && latestStats.elapsed_s > 0 && latestStats.evaluations
                  ? ` (${(latestStats.evaluations / latestStats.elapsed_s).toFixed(1)} 局/s)`
                  : ''}
              </div>
            )}
            <div
              style={{
                maxHeight: 130,
                overflowY: 'auto',
                padding: 10,
                borderRadius: 10,
                background: 'var(--ax-surface-soft)',
                fontSize: 12,
                fontFamily: 'var(--ax-mono)',
                display: 'flex',
                flexDirection: 'column',
                gap: 3,
              }}
            >
              {logs.map((line, i) => (
                <div key={i}>{line}</div>
              ))}
            </div>
          </div>
        )}

        {errMsg && <div style={{ color: 'var(--ax-danger)', fontSize: 13, fontWeight: 600 }}>{errMsg}</div>}

        <div style={{ display: 'flex', justifyContent: 'flex-end', gap: 8 }}>
          {running ? (
            <button type="button" className="ax-btn is-sm" onClick={handleCancel}>
              <Square size={13} /> 中止搜索
            </button>
          ) : (
            <>
              <button type="button" className="ax-btn is-sm" onClick={onClose}>
                关闭
              </button>
              <button type="button" className="ax-btn is-sm is-primary" onClick={() => void handleStart()}>
                <Sparkles size={14} /> 开始自动搜轴
              </button>
            </>
          )}
        </div>
      </div>
    </div>
  );
};
