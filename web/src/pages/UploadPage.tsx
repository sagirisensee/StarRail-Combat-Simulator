import React, { useRef, useState } from 'react';
import {
  ArrowRight,
  CheckCircle2,
  Database,
  Download,
  FileJson,
  Layers,
  Play,
  ShieldAlert,
  Sparkles,
  Swords,
  UploadCloud,
  Zap,
} from 'lucide-react';
import { AvatarMedallion } from '../components/AvatarMedallion';
import { CharacterCard } from '../components/CharacterCard';
import { challengeModeLabel, scoringModeLabel } from '../lib/dict';
import { useWorkspace } from '../state/workspace';

export const UploadPage: React.FC = () => {
  const {
    backendOk,
    session,
    rawLogText,
    activeSampleFile,
    charDbFilename,
    loadingSession,
    reconciling,
    reconcileReport,
    navigate,
    loadLogFile,
    loadDemoSession,
    setCharDbFile,
    runReconcile,
    startManualBattle,
    exportTimeline,
  } = useWorkspace();

  const logInputRef = useRef<HTMLInputElement>(null);
  const dbInputRef = useRef<HTMLInputElement>(null);
  const [dragOver, setDragOver] = useState(false);

  const handleLogFiles = async (files: FileList | null) => {
    const file = files?.[0];
    if (!file) return;
    const text = await file.text();
    await loadLogFile(text, file.name);
  };

  const handleDbFiles = async (files: FileList | null) => {
    const file = files?.[0];
    if (!file) return;
    try {
      const text = await file.text();
      const parsed = JSON.parse(text) as Record<string, unknown>;
      setCharDbFile(file.name, parsed);
    } catch {
      alert('角色档案 JSON 格式解析失败，请检查文件格式。');
    }
  };

  return (
    <div
      className={session ? 'ax-upload-loaded' : 'ax-upload-landing'}
      style={{ display: 'flex', flexDirection: 'column', gap: 18 }}
    >
      {!session && (
        <section className="ax-landing-banner">
          <div style={{ display: 'flex', flexDirection: 'column', gap: 8 }}>
            <div style={{ display: 'flex', alignItems: 'center', gap: 10, flexWrap: 'wrap' }}>
              <h1 style={{ margin: 0, fontSize: 24, fontWeight: 800, letterSpacing: '-0.02em' }}>
                星穹行动轴 · 排轴与自动优化
              </h1>
              <span className="ax-badge is-brand">高精度模拟</span>
            </div>
            <p style={{ margin: 0, fontSize: 13.5, color: 'var(--ax-ink-muted)', maxWidth: 560, lineHeight: 1.6 }}>
              拖入战斗记录即可还原四角色面板与时间轴，一键搜出更低轮次与更优大招时机，也支持逐动手动微调。
            </p>
          </div>
          <div className="ax-landing-avatars" aria-hidden="true">
            <AvatarMedallion name="长夜月" avatarId={1413} element="Ice" size={44} />
            <AvatarMedallion name="风堇" avatarId={1409} element="Wind" size={44} />
            <AvatarMedallion name="昔涟" avatarId={1415} element="Ice" size={44} />
            <AvatarMedallion name="流萤" avatarId={1310} element="Fire" size={44} />
            <AvatarMedallion name="卡芙卡" avatarId={1005} element="Lightning" size={44} />
          </div>
        </section>
      )}

      {/* 上传双区 */}
      <section className="ax-upload-hero">
        <div
          className={`ax-dropzone ${dragOver ? 'is-dragover' : ''}`}
          role="button"
          tabIndex={0}
          onClick={() => logInputRef.current?.click()}
          onKeyDown={(e) => {
            if (e.key === 'Enter' || e.key === ' ') logInputRef.current?.click();
          }}
          onDragOver={(e) => {
            e.preventDefault();
            setDragOver(true);
          }}
          onDragLeave={() => setDragOver(false)}
          onDrop={(e) => {
            e.preventDefault();
            setDragOver(false);
            void handleLogFiles(e.dataTransfer.files);
          }}
        >
          <input
            ref={logInputRef}
            type="file"
            accept=".jsonl,.json,.txt"
            style={{ display: 'none' }}
            onChange={(e) => void handleLogFiles(e.target.files)}
          />
          <div style={{ display: 'flex', alignItems: 'center', gap: 10 }}>
            <span
              style={{
                width: 40,
                height: 40,
                borderRadius: 12,
                background: 'var(--ax-rose-soft)',
                color: 'var(--ax-rose)',
                display: 'grid',
                placeItems: 'center',
              }}
            >
              <UploadCloud size={21} />
            </span>
            <div>
              <h2 style={{ margin: 0, fontSize: 17 }}>导入战斗日志 (.jsonl)</h2>
              <span style={{ fontSize: 12.5, color: 'var(--ax-ink-muted)' }}>
                拖拽或点击选择战斗录像文件，自动还原角色面板与行动轴。
              </span>
            </div>
          </div>

          <div style={{ display: 'flex', flexWrap: 'wrap', gap: 8, marginTop: 4 }}>
            <button
              type="button"
              className="ax-btn is-primary is-sm"
              disabled={loadingSession}
              onClick={(e) => {
                e.stopPropagation();
                logInputRef.current?.click();
              }}
            >
              <FileJson size={14} />
              {loadingSession ? '解析中...' : '选择 .jsonl 文件'}
            </button>
            <button
              type="button"
              className="ax-btn is-sm"
              onClick={(e) => {
                e.stopPropagation();
                loadDemoSession();
              }}
            >
              <Sparkles size={14} />
              加载内置演示轴
            </button>
          </div>
        </div>

        <div className="ax-dropzone-secondary">
          <input
            ref={dbInputRef}
            type="file"
            accept=".json"
            style={{ display: 'none' }}
            onChange={(e) => void handleDbFiles(e.target.files)}
          />
          <div style={{ display: 'flex', alignItems: 'center', gap: 10 }}>
            <span
              style={{
                width: 36,
                height: 36,
                borderRadius: 10,
                background: 'var(--ax-brand-soft)',
                color: 'var(--ax-brand)',
                display: 'grid',
                placeItems: 'center',
              }}
            >
              <Database size={18} />
            </span>
            <div>
              <strong style={{ fontSize: 14 }}>可选：导入角色遗器档案 (.json)</strong>
              <div style={{ fontSize: 12, color: 'var(--ax-ink-muted)' }}>
                支持 HoYoLAB、FreeSR (freesr-data.json) 及导出档案，用于补充展示遗器词条明细。
              </div>
            </div>
          </div>

          <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 8 }}>
            <span className="ax-badge">
              {charDbFilename ? `已载入: ${charDbFilename}` : '未载入（使用日志自带面板）'}
            </span>
            <button type="button" className="ax-btn is-sm" onClick={() => dbInputRef.current?.click()}>
              导入档案 JSON
            </button>
          </div>
        </div>
      </section>

      {/* 未载入日志时的功能引导卡片（消除底部大片留白） */}
      {!session && (
        <section className="ax-feature-grid">
          <div className="ax-feature-card">
            <span className="ax-feature-icon is-rose">
              <Zap size={18} />
            </span>
            <strong>自动压轴优化</strong>
            <p>
              多核并行搜索全队 E/A 轮转、单拐/忆灵指向与大招时机，支持 AI 辅助提出分波集火与轮换单拐策略。
            </p>
          </div>
          <div className="ax-feature-card">
            <span className="ax-feature-icon is-brand">
              <Layers size={18} />
            </span>
            <strong>面板与遗器还原</strong>
            <p>
              自动解析四角色战前面板、光锥叠影与套装效果，并兼容 HoYoLAB、FreeSR 与导出档案查看副词条。
            </p>
          </div>
          <div className="ax-feature-card">
            <span className="ax-feature-icon is-teal">
              <Swords size={18} />
            </span>
            <strong>逐动手动排轴</strong>
            <p>
              像实战一样逐回合选择普攻、战技与终结技插队，实时观察战技点、能量与行动值，支持导出分享。
            </p>
          </div>
        </section>
      )}

      {/* 已载入会话总览与四角色卡 */}
      {session && (
        <>
          <section className="ax-card ax-summary-strip">
            <div className="ax-kpi-group">
              <div className="ax-kpi">
                <span className="ax-kpi-label">当前关卡</span>
                <span className="ax-kpi-value" style={{ display: 'flex', alignItems: 'center', gap: 6, flexWrap: 'wrap' }}>
                  <span>{session.meta.stage_name}</span>
                  <small style={{ fontSize: 12, color: 'var(--ax-ink-muted)' }}>#{session.meta.stage_id}</small>
                  <span className="ax-badge is-brand" style={{ fontSize: 11 }}>
                    {session.meta.challenge_mode_label || challengeModeLabel(session.meta.challenge_mode)} ·{' '}
                    {session.meta.scoring_mode_label || scoringModeLabel(session.meta.scoring_mode)}
                  </span>
                </span>
              </div>
              <div className="ax-kpi">
                <span className="ax-kpi-label">轮次 / AV</span>
                <span className="ax-kpi-value">
                  {session.meta.final_cycle}T · {session.meta.final_av.toFixed(2)} AV
                </span>
              </div>
              <div className="ax-kpi">
                <span className="ax-kpi-label">实录总伤害 / DPAV</span>
                <span className="ax-kpi-value">
                  {Math.round(session.meta.total_damage).toLocaleString()} · {session.meta.dpav.toFixed(0)}/AV
                </span>
              </div>
              <div className="ax-kpi">
                <span className="ax-kpi-label">我方回合 / 终结技</span>
                <span className="ax-kpi-value">
                  {session.meta.turn_count} 动 · {session.meta.ult_count} 大
                </span>
              </div>
            </div>

            <div style={{ display: 'flex', flexWrap: 'wrap', gap: 8 }}>
              {(rawLogText || activeSampleFile) && (
                <button
                  type="button"
                  className="ax-btn is-sm"
                  disabled={!backendOk || reconciling}
                  onClick={() => void runReconcile()}
                >
                  {reconciling ? '校验中...' : '校验模拟精度'}
                </button>
              )}
              <button type="button" className="ax-btn is-sm" onClick={() => exportTimeline('md')}>
                <Download size={14} />
                导出原日志轴 (MD)
              </button>
              <button
                type="button"
                className="ax-btn is-sm is-brand"
                disabled={!backendOk || !session.pre_battle_team.length}
                onClick={() => {
                  navigate('battle');
                  void startManualBattle();
                }}
              >
                <Swords size={14} />
                直接手动排轴
              </button>
              <button type="button" className="ax-btn is-sm is-primary" onClick={() => navigate('timeline')}>
                <Play size={14} />
                进入行动轴工坊
                <ArrowRight size={14} />
              </button>
            </div>
          </section>

          {session.meta.maze_buff_names && session.meta.maze_buff_names.length > 0 && (
            <div style={{ display: 'flex', flexWrap: 'wrap', gap: 6, alignItems: 'center' }}>
              <span style={{ fontSize: 12, color: 'var(--ax-ink-muted)', fontWeight: 600 }}>环境 / 秘技 Buff：</span>
              {session.meta.maze_buff_names.slice(0, 10).map((b, idx) => (
                <span key={idx} className="ax-badge">
                  {b}
                </span>
              ))}
            </div>
          )}

          {reconcileReport && (
            <section
              className="ax-card"
              style={{
                padding: '12px 16px',
                borderColor: reconcileReport.passed ? 'var(--ax-teal)' : 'var(--ax-danger)',
                background: reconcileReport.passed ? 'var(--ax-teal-soft)' : 'var(--ax-danger-soft)',
                display: 'flex',
                flexWrap: 'wrap',
                alignItems: 'center',
                justifyContent: 'space-between',
                gap: 12,
              }}
            >
              <div style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
                {reconcileReport.passed ? (
                  <CheckCircle2 size={18} color="var(--ax-teal)" />
                ) : (
                  <ShieldAlert size={18} color="var(--ax-danger)" />
                )}
                <strong>
                  {reconcileReport.passed
                    ? '实机伤害校验通过（误差 < 0.0001%）'
                    : '实机伤害校验存在偏差'}
                </strong>
              </div>
              <div style={{ display: 'flex', flexWrap: 'wrap', gap: 14, fontSize: 12.5, fontFamily: 'var(--ax-mono)' }}>
                <span>总伤误差={(reconcileReport.total_err * 100).toFixed(6)}%</span>
                <span>单动最大={(reconcileReport.max_turn_err * 100).toFixed(6)}%</span>
                <span>回合={reconcileReport.turn_matched}/{reconcileReport.turn_total}</span>
                <span>大招={reconcileReport.ult_matched}/{reconcileReport.ult_total}</span>
                <span>错配={reconcileReport.enemy_hit_mismatches_count}</span>
                <span>补能={reconcileReport.ult_energy_granted.toFixed(2)}</span>
              </div>
            </section>
          )}

          <section className="ax-char-grid">
            {session.characters.map((ch) => (
              <CharacterCard key={`${ch.uid}-${ch.slot}`} card={ch} />
            ))}
          </section>
        </>
      )}
    </div>
  );
};
