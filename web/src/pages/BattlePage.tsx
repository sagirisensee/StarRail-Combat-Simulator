import React, { useEffect, useMemo, useState } from 'react';
import { Bot, Check, RotateCcw, Save, Shield, Swords, Undo2, X, Zap } from 'lucide-react';
import { AvatarMedallion } from '../components/AvatarMedallion';
import { resolveSkillType, shouldShowSkillTypeBadge } from '../lib/dict';
import { useWorkspace } from '../state/workspace';
import type { StageAllyUnit, StageEnemyUnit } from '../types';

export const BattlePage: React.FC = () => {
  const {
    backendOk,
    session,
    manualStepData,
    manualDecisions,
    manualBusy,
    navigate,
    startManualBattle,
    submitManualDecision,
    undoManualDecision,
    resetManualBattle,
    autoFinishManualBattle,
    applyManualPlanToTimeline,
  } = useWorkspace();

  const [selectedTarget, setSelectedTarget] = useState<string>('');
  const [ultQueue, setUltQueue] = useState<Array<{ actor: string; target?: string | null }>>([]);
  const [inspectModsUnit, setInspectModsUnit] = useState<StageAllyUnit | StageEnemyUnit | null>(null);
  const [logOpen, setLogOpen] = useState(true);

  useEffect(() => {
    if (backendOk && session && session.pre_battle_team.length > 0 && !manualStepData && !manualBusy) {
      void startManualBattle();
    }
  }, [backendOk, manualBusy, manualStepData, session, startManualBattle]);

  const state = manualStepData?.state ?? null;
  const prompt = state?.prompt ?? null;

  useEffect(() => {
    setUltQueue([]);
    if (!prompt) {
      setSelectedTarget('');
      return;
    }
    if (prompt.kind === 'turn_action' || prompt.kind === 'insert_action') {
      const defTgt = prompt.skill_targets[0] ?? prompt.basic_targets[0] ?? '';
      setSelectedTarget(defTgt);
    } else if (prompt.kind === 'ultimate_window') {
      const first = prompt.ready_ults[0];
      setSelectedTarget(first?.candidates[0] ?? '');
    }
  }, [prompt]);

  const currentActorName =
    prompt?.kind === 'turn_action' || prompt?.kind === 'insert_action'
      ? prompt.actor
      : state?.active_actor ?? '';

  const allTargetsForUnit = useMemo(() => {
    if (!prompt) return [];
    if (prompt.kind === 'turn_action' || prompt.kind === 'insert_action') {
      return Array.from(new Set([...prompt.skill_targets, ...prompt.basic_targets]));
    }
    return [];
  }, [prompt]);

  if (!session || !session.pre_battle_team.length) {
    return (
      <div className="ax-card" style={{ padding: 36, textAlign: 'center', display: 'grid', gap: 12, justifyItems: 'center' }}>
        <Swords size={36} color="var(--ax-brand)" />
        <h3 style={{ margin: 0 }}>请先导入包含战前面板的 V2 日志</h3>
        <p style={{ margin: 0, color: 'var(--ax-ink-muted)', maxWidth: 460 }}>
          手动排轴需要 4 名角色的完整战前面板与关卡 ID。请在「日志导入」页选择仓库样本或拖入 .jsonl 后启动。
        </p>
        <button type="button" className="ax-btn is-primary" onClick={() => navigate('upload')}>
          前往日志导入页
        </button>
      </div>
    );
  }

  if (!backendOk) {
    return (
      <div className="ax-card" style={{ padding: 28, display: 'grid', gap: 12 }}>
        <h3 style={{ margin: 0 }}>手动排轴需要连接本地 Python FastAPI VM 引擎</h3>
        <p style={{ margin: 0, color: 'var(--ax-ink-muted)' }}>
          在仓库根目录运行下方命令即可开启官方 VM 逐动交互引擎（支持 10 大终结技窗口、撤销与状态保存）：
        </p>
        <pre
          style={{
            margin: 0,
            padding: '10px 14px',
            borderRadius: 10,
            background: 'var(--ax-surface-soft)',
            fontFamily: 'var(--ax-mono)',
            fontSize: 13,
          }}
        >
          python scripts/run_web_server.py
        </pre>
      </div>
    );
  }

  if (!state) {
    return (
      <div className="ax-card" style={{ padding: 36, textAlign: 'center' }}>
        正在初始化官方 VM 手动战斗舞台...
      </div>
    );
  }

  const toggleUltCast = (actor: string, defaultTgt: string | null) => {
    setUltQueue((prev) => {
      const idx = prev.findIndex((x) => x.actor === actor);
      if (idx >= 0) return prev.filter((x) => x.actor !== actor);
      return [...prev, { actor, target: defaultTgt }];
    });
  };

  const updateUltCastTarget = (actor: string, tgt: string) => {
    setUltQueue((prev) => prev.map((x) => (x.actor === actor ? { ...x, target: tgt } : x)));
  };

  return (
    <div style={{ display: 'flex', flexDirection: 'column', gap: 14 }}>
      <section className="ax-stage-arena">
        {/* 顶栏状态与工具 */}
        <header className="ax-stage-head">
          <div className="ax-stage-metrics">
            <span className="ax-stage-chip">第 {state.cycle + 1} 轮 ({state.cycle}T)</span>
            <span className="ax-stage-chip">Wave {state.wave}</span>
            <span className="ax-stage-chip">AV {state.av.toFixed(2)}</span>
            <span className="ax-stage-chip is-gold">总伤 {Math.round(state.total_damage).toLocaleString()}</span>
            {(state.elation_points > 0 || state.in_elation_time) && (
              <span className="ax-stage-chip is-gold">
                笑点 {state.elation_points} {state.in_elation_time ? '· 阿哈时刻' : ''}
              </span>
            )}
          </div>

          <div style={{ display: 'flex', flexWrap: 'wrap', gap: 8 }}>
            <button
              type="button"
              className="ax-stage-btn"
              disabled={manualBusy || manualDecisions.length === 0}
              onClick={() => void undoManualDecision()}
            >
              <Undo2 size={14} /> 撤销 ({manualDecisions.length})
            </button>
            <button
              type="button"
              className="ax-stage-btn"
              disabled={manualBusy}
              onClick={() => void resetManualBattle()}
            >
              <RotateCcw size={14} /> 重开
            </button>
            {manualStepData?.status !== 'finished' && (
              <button
                type="button"
                className="ax-stage-btn"
                disabled={manualBusy}
                onClick={() => void autoFinishManualBattle()}
              >
                <Bot size={14} /> 托管余下回合
              </button>
            )}
            <button
              type="button"
              className="ax-stage-btn is-ult"
              disabled={manualBusy}
              onClick={() => void applyManualPlanToTimeline()}
            >
              <Save size={14} /> 保存方案回行动轴
            </button>
          </div>
        </header>

        {/* 主战场 + 右侧实时行动条 */}
        <div className="ax-stage-body">
          <div className="ax-stage-field">
            {/* 敌方阵地 */}
            <div className="ax-enemy-row">
              {state.enemies.map((en) => {
                const hpPct = Math.max(0, Math.min(100, (en.current_hp / en.max_hp) * 100));
                const toughPct = en.max_toughness > 0 ? Math.max(0, Math.min(100, (en.current_toughness / en.max_toughness) * 100)) : 0;
                const targeted = selectedTarget === en.name;
                return (
                  <div
                    key={en.name}
                    className={`ax-enemy-unit ${targeted ? 'is-targeted' : ''}`}
                    onClick={() => setSelectedTarget(en.name)}
                    role="button"
                    tabIndex={0}
                  >
                    <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center', gap: 6 }}>
                      <strong style={{ fontSize: 13.5 }}>
                        {en.name} {en.is_boss ? '★' : ''}
                      </strong>
                      <button
                        type="button"
                        className="ax-stage-btn"
                        style={{ height: 22, padding: '0 8px', fontSize: 11 }}
                        onClick={(e) => {
                          e.stopPropagation();
                          setInspectModsUnit(en);
                        }}
                      >
                        Buff {en.modifiers.length}
                      </button>
                    </div>

                    <div style={{ fontSize: 11.5, color: 'var(--st-muted)', display: 'flex', justifyContent: 'space-between' }}>
                      <span>HP {Math.round(en.current_hp).toLocaleString()}</span>
                      <span>{hpPct.toFixed(1)}%</span>
                    </div>
                    <div className="ax-meter-track">
                      <div className="ax-meter-fill is-enemy-hp" style={{ width: `${hpPct}%` }} />
                    </div>

                    {en.max_toughness > 0 && (
                      <>
                        <div style={{ fontSize: 11, color: 'var(--st-muted)', display: 'flex', justifyContent: 'space-between' }}>
                          <span>{en.is_broken ? '已破韧' : '韧性'}</span>
                          <span>
                            {Math.round(en.current_toughness)} / {Math.round(en.max_toughness)}
                          </span>
                        </div>
                        <div className="ax-meter-track">
                          <div className="ax-meter-fill is-tough" style={{ width: `${toughPct}%` }} />
                        </div>
                      </>
                    )}

                    {en.weaknesses.length > 0 && (
                      <div style={{ fontSize: 11, color: 'var(--st-muted)' }}>弱点: {en.weaknesses.join(' · ')}</div>
                    )}
                  </div>
                );
              })}
            </div>

            {/* 中央当前回合播报 */}
            <div className="ax-turn-callout">
              {manualStepData?.status === 'finished' ? (
                <>
                  <strong style={{ color: state.cleared ? 'var(--st-ally)' : 'var(--st-enemy)' }}>
                    {state.cleared ? '战斗通关！' : state.team_wiped ? '我方团灭' : '已达到预算上限'}
                  </strong>
                  <span>
                    {state.cycle}T · {state.av.toFixed(2)} AV · 总伤害 {Math.round(state.total_damage).toLocaleString()}
                  </span>
                </>
              ) : prompt?.kind === 'ultimate_window' ? (
                <>
                  <strong style={{ color: 'var(--st-ult)' }}>终结技插队窗口 · {prompt.window_label}</strong>
                  <span>
                    可释放: {prompt.ready_ults.map((u) => u.actor).join(' / ')}（点击下方排队施放或跳过）
                  </span>
                </>
              ) : (
                <>
                  <strong>
                    {currentActorName} 的{prompt?.kind === 'insert_action' ? '连动 / 忆灵回合' : '回合'}
                  </strong>
                  <span>
                    {prompt?.kind === 'turn_action'
                      ? `第 ${prompt.turn_index} 动 · 消耗 ${prompt.sp_cost} 点战技点`
                      : `AV ${state.av.toFixed(2)}`}
                  </span>
                </>
              )}
            </div>

            {/* 我方站位与实时能量/血条 */}
            <div className="ax-ally-row">
              {state.allies.map((al) => {
                const hpPct = Math.max(0, Math.min(100, (al.current_hp / al.max_hp) * 100));
                const enPct = al.max_energy > 0 ? Math.max(0, Math.min(100, (al.energy / al.max_energy) * 100)) : 0;
                const targeted = selectedTarget === al.name;
                return (
                  <div
                    key={al.name}
                    className={`ax-ally-unit ${currentActorName === al.name ? 'is-active' : ''} ${
                      targeted ? 'is-targeted' : ''
                    } ${!al.alive ? 'is-down' : ''}`}
                    onClick={() => {
                      if (allTargetsForUnit.includes(al.name)) setSelectedTarget(al.name);
                    }}
                  >
                    <AvatarMedallion
                      name={al.name}
                      element={al.element}
                      size={50}
                      ultReady={al.can_ult}
                    />
                    <div style={{ display: 'flex', alignItems: 'center', gap: 6 }}>
                      <strong style={{ fontSize: 13 }}>{al.name}</strong>
                      {al.is_memosprite && <span className="ax-stage-chip">忆灵</span>}
                    </div>

                    <div className="ax-ally-bars">
                      <div style={{ display: 'flex', justifyContent: 'space-between' }}>
                        <span>
                          HP {Math.round(al.current_hp)}
                          {al.shield > 0 ? ` (+${Math.round(al.shield)})` : ''}
                        </span>
                        <span>{hpPct.toFixed(0)}%</span>
                      </div>
                      <div className="ax-meter-track">
                        <div className="ax-meter-fill is-ally-hp" style={{ width: `${hpPct}%` }} />
                      </div>

                      {al.max_energy > 0 && (
                        <>
                          <div style={{ display: 'flex', justifyContent: 'space-between' }}>
                            <span>能量</span>
                            <span style={{ color: al.can_ult ? 'var(--st-ult)' : undefined }}>
                              {Math.round(al.energy)}/{Math.round(al.max_energy)}
                            </span>
                          </div>
                          <div className="ax-meter-track">
                            <div
                              className={`ax-meter-fill is-energy ${al.can_ult ? 'is-full' : ''}`}
                              style={{ width: `${enPct}%` }}
                            />
                          </div>
                        </>
                      )}
                    </div>

                    <button
                      type="button"
                      className="ax-stage-btn"
                      style={{ height: 24, padding: '0 10px', fontSize: 11, width: '100%', justifyContent: 'center' }}
                      onClick={(e) => {
                        e.stopPropagation();
                        setInspectModsUnit(al);
                      }}
                    >
                      <Shield size={11} /> Buff ({al.modifiers.length})
                    </button>
                  </div>
                );
              })}
            </div>
          </div>

          {/* 右侧实时行动条 */}
          <aside className="ax-action-bar">
            <h4>行动轴</h4>
            {state.action_bar.map((tok, i) => (
              <div
                key={`${tok.name}-${i}`}
                className={`ax-bar-token ${tok.is_active ? 'is-active' : ''} ${tok.is_enemy ? 'is-enemy' : ''}`}
              >
                <span className="ax-bar-av">{tok.is_active ? '当前' : `${tok.remaining_av.toFixed(1)}`}</span>
                <AvatarMedallion
                  name={tok.name}
                  element={tok.element}
                  size={24}
                  square={tok.is_enemy || tok.is_countdown}
                />
                <span style={{ overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap', fontWeight: 600 }}>
                  {tok.name}
                </span>
              </div>
            ))}
          </aside>
        </div>

        {/* 底部交互指令台 */}
        <footer className="ax-command-deck">
          <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', flexWrap: 'wrap', gap: 10 }}>
            <div style={{ display: 'flex', alignItems: 'center', gap: 10 }}>
              <span style={{ fontSize: 12.5, color: 'var(--st-muted)', fontWeight: 700 }}>战技点</span>
              <div className="ax-sp-orbs">
                {Array.from({ length: state.max_sp }).map((_, idx) => (
                  <span key={idx} className={`ax-sp-orb ${idx < state.sp ? 'is-on' : ''}`} />
                ))}
              </div>
              <strong style={{ fontSize: 13 }}>
                {state.sp} / {state.max_sp}
              </strong>
            </div>
            {manualBusy && <span style={{ fontSize: 12.5, color: 'var(--st-ult)' }}>VM 结算推进中...</span>}
          </div>

          {(prompt?.kind === 'turn_action' || prompt?.kind === 'insert_action') && (
            <div className="ax-cmd-row">
              <div style={{ display: 'flex', flexWrap: 'wrap', alignItems: 'center', gap: 8 }}>
                <span style={{ fontSize: 12.5, color: 'var(--st-muted)' }}>目标：</span>
                {allTargetsForUnit.length === 0 ? (
                  <span style={{ fontSize: 12.5, color: 'var(--st-muted)' }}>自身 / 群体技能</span>
                ) : (
                  allTargetsForUnit.map((t) => (
                    <button
                      key={t}
                      type="button"
                      className="ax-stage-btn"
                      style={{
                        height: 30,
                        fontSize: 12,
                        borderColor: selectedTarget === t ? 'var(--st-ult)' : undefined,
                        color: selectedTarget === t ? 'var(--st-ult)' : undefined,
                      }}
                      onClick={() => setSelectedTarget(t)}
                    >
                      {t}
                    </button>
                  ))
                )}
              </div>

              <div style={{ display: 'flex', flexWrap: 'wrap', gap: 8 }}>
                <button
                  type="button"
                  className="ax-stage-btn"
                  disabled={manualBusy}
                  onClick={() =>
                    void submitManualDecision({
                      kind: prompt.kind === 'insert_action' ? 'insert' : 'turn',
                      actor: prompt.actor,
                      action: 'basic',
                      target: selectedTarget || prompt.basic_targets[0] || null,
                    })
                  }
                >
                  普攻 (A)
                </button>
                <button
                  type="button"
                  className="ax-stage-btn is-skill"
                  disabled={manualBusy || !prompt.can_skill}
                  onClick={() =>
                    void submitManualDecision({
                      kind: prompt.kind === 'insert_action' ? 'insert' : 'turn',
                      actor: prompt.actor,
                      action: 'skill',
                      target: selectedTarget || prompt.skill_targets[0] || null,
                    })
                  }
                >
                  战技 (E) {!prompt.can_skill ? '(SP不足)' : ''}
                </button>
                {prompt.kind === 'insert_action' && prompt.allow_stop && (
                  <button
                    type="button"
                    className="ax-stage-btn"
                    disabled={manualBusy}
                    onClick={() =>
                      void submitManualDecision({
                        kind: 'insert',
                        actor: prompt.actor,
                        action: 'stop',
                      })
                    }
                  >
                    结束连段
                  </button>
                )}
              </div>
            </div>
          )}

          {prompt?.kind === 'ultimate_window' && (
            <div style={{ display: 'flex', flexDirection: 'column', gap: 10 }}>
              <div style={{ display: 'flex', flexWrap: 'wrap', gap: 10 }}>
                {prompt.ready_ults.map((ru) => {
                  const qIdx = ultQueue.findIndex((q) => q.actor === ru.actor);
                  const picked = qIdx >= 0;
                  const curTgt = picked ? ultQueue[qIdx].target || ru.candidates[0] || '' : ru.candidates[0] || '';
                  return (
                    <div
                      key={ru.actor}
                      style={{
                        padding: '8px 12px',
                        borderRadius: 12,
                        border: `1.5px solid ${picked ? 'var(--st-ult)' : 'var(--st-border)'}`,
                        background: 'var(--st-panel-2)',
                        display: 'flex',
                        alignItems: 'center',
                        gap: 10,
                      }}
                    >
                      <button
                        type="button"
                        className={`ax-stage-btn ${picked ? 'is-ult' : ''}`}
                        style={{ height: 30, fontSize: 12.5 }}
                        onClick={() => toggleUltCast(ru.actor, ru.candidates[0] ?? null)}
                      >
                        <Zap size={13} />
                        {picked ? `#${qIdx + 1} ${ru.actor}` : `选定 ${ru.actor}`}
                      </button>

                      {picked && ru.candidates.length > 0 && (
                        <select
                          className="ax-select"
                          style={{ height: 30, background: 'var(--st-panel)', color: 'var(--st-ink)' }}
                          value={curTgt}
                          onChange={(e) => updateUltCastTarget(ru.actor, e.target.value)}
                        >
                          {ru.candidates.map((c) => (
                            <option key={c} value={c}>
                              目标: {c}
                            </option>
                          ))}
                        </select>
                      )}
                    </div>
                  );
                })}
              </div>

              <div style={{ display: 'flex', justifyContent: 'flex-end', gap: 8 }}>
                <button
                  type="button"
                  className="ax-stage-btn"
                  disabled={manualBusy}
                  onClick={() => void submitManualDecision({ kind: 'ult', casts: [] })}
                >
                  跳过 / 憋大
                </button>
                <button
                  type="button"
                  className="ax-stage-btn is-ult"
                  disabled={manualBusy || ultQueue.length === 0}
                  onClick={() => void submitManualDecision({ kind: 'ult', casts: ultQueue })}
                >
                  <Check size={14} /> 释放已选终结技 ({ultQueue.length})
                </button>
              </div>
            </div>
          )}

          {manualStepData?.status === 'finished' && (
            <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center', flexWrap: 'wrap', gap: 10 }}>
              <span style={{ fontSize: 13 }}>
                已完成手动排轴（共记录 {manualDecisions.length} 次手操决策）。可将此轴同步回「行动轴工坊」继续精调或导出。
              </span>
              <button type="button" className="ax-stage-btn is-ult" onClick={() => void applyManualPlanToTimeline()}>
                <Save size={14} /> 转存为 RotationPlan 并返回行动轴
              </button>
            </div>
          )}
        </footer>

        {/* 折叠战斗日志 */}
        <div className="ax-stage-log">
          <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center' }}>
            <strong style={{ cursor: 'pointer' }} onClick={() => setLogOpen((v) => !v)}>
              实时战斗日志 ({state.timeline.length} 步) {logOpen ? '▾' : '▸'}
            </strong>
          </div>
          {logOpen && (
            <div className="ax-stage-log-list">
              {state.timeline.slice(-24).reverse().map((row) => {
                const skillType = resolveSkillType(row);
                const showType = shouldShowSkillTypeBadge(row.skill_name, skillType);
                return (
                  <div key={row.seq} style={{ display: 'flex', justifyContent: 'space-between', gap: 12 }}>
                    <span className="ax-stage-log-entry">
                      <code>#{row.seq}</code> [{row.av.toFixed(1)} AV] {row.actor} · {row.skill_name}
                      {showType && skillType && (
                        <span className={`ax-stage-skill-type is-${skillType.tone}`}>
                          {skillType.label}
                        </span>
                      )}
                    </span>
                    {row.damage > 0 && <strong style={{ color: 'var(--st-ult)' }}>{Math.round(row.damage).toLocaleString()}</strong>}
                  </div>
                );
              })}
            </div>
          )}
        </div>
      </section>

      {/* Buff / Modifier 检查浮窗 */}
      {inspectModsUnit && (
        <div className="ax-modal-backdrop" onClick={() => setInspectModsUnit(null)}>
          <div className="ax-modal" style={{ width: 'min(520px, 100%)' }} onClick={(e) => e.stopPropagation()}>
            <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center' }}>
              <strong style={{ fontSize: 15 }}>
                {inspectModsUnit.name} · 激活状态 ({inspectModsUnit.modifiers.length} 项)
              </strong>
              <button type="button" className="ax-btn is-ghost is-sm" onClick={() => setInspectModsUnit(null)}>
                <X size={15} />
              </button>
            </div>
            {inspectModsUnit.modifiers.length === 0 ? (
              <span style={{ color: 'var(--ax-ink-muted)', fontSize: 13 }}>当前无激活 Modifier。</span>
            ) : (
              <div style={{ display: 'grid', gap: 6, maxHeight: 360, overflowY: 'auto' }}>
                {inspectModsUnit.modifiers.map((m, idx) => (
                  <div key={idx} className="ax-reason-item">
                    <div style={{ display: 'flex', justifyContent: 'space-between' }}>
                      <strong>{m.name}</strong>
                      <span className="ax-badge">
                        层 {m.layer}/{m.max_layer} · 剩余 {m.life_time !== null ? `${m.life_time}T` : '∞'}
                      </span>
                    </div>
                    <span style={{ fontSize: 11.5, color: 'var(--ax-ink-muted)' }}>来源: {m.caster}</span>
                  </div>
                ))}
              </div>
            )}
          </div>
        </div>
      )}
    </div>
  );
};
