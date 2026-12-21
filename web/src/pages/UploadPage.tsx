import React, { useRef, useState } from 'react';
import {
  ArrowRight,
  CheckCircle2,
  Database,
  FileJson,
  Play,
  Plus,
  ShieldAlert,
  Sparkles,
  Swords,
  Target,
  Trash2,
  UploadCloud,
  Users,
} from 'lucide-react';
import { AvatarMedallion } from '../components/AvatarMedallion';
import { CharacterCard } from '../components/CharacterCard';
import { challengeModeLabel, scoringModeLabel } from '../lib/dict';
import { useWorkspace } from '../state/workspace';

export const UploadPage: React.FC = () => {
  const {
    backendOk,
    samples,
    savedTeams,
    activeTeamId,
    selectSavedTeam,
    renameSavedTeam,
    deleteSavedTeam,
    session,
    rawLogText,
    activeSampleFile,
    charDbFilename,
    loadingSession,
    reconciling,
    reconcileReport,
    navigate,
    loadLogFile,
    loadSampleLog,
    loadDemoSession,
    setCharDbFile,
    runReconcile,
    startManualBattle,
  } = useWorkspace();

  const logInputRef = useRef<HTMLInputElement>(null);
  const dbInputRef = useRef<HTMLInputElement>(null);
  const [dragOver, setDragOver] = useState(false);

  const activeTeam = savedTeams.find((t) => t.id === activeTeamId) ?? null;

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
    <div className="ax-teams-layout">
      <input
        ref={logInputRef}
        type="file"
        accept=".jsonl,.json,.txt"
        style={{ display: 'none' }}
        onChange={(e) => {
          void handleLogFiles(e.target.files);
          e.target.value = '';
        }}
      />
      <input
        ref={dbInputRef}
        type="file"
        accept=".json"
        style={{ display: 'none' }}
        onChange={(e) => {
          void handleDbFiles(e.target.files);
          e.target.value = '';
        }}
      />

      {/* feifeifox 风格左侧队伍列表栏 */}
      <aside className="ax-card ax-teams-rail">
        <div className="ax-teams-rail-head">
          <strong style={{ fontSize: 13.5, display: 'inline-flex', alignItems: 'center', gap: 6 }}>
            <Users size={15} color="var(--ax-rose)" />
            队伍列表 ({savedTeams.length})
          </strong>
          <button
            type="button"
            className="ax-btn is-sm is-primary"
            disabled={loadingSession}
            onClick={() => logInputRef.current?.click()}
            title="导入一次角色配置到队伍列表"
          >
            <Plus size={13} />
            导入角色
          </button>
        </div>

        <div className="ax-teams-list">
          {savedTeams.length === 0 ? (
            <div style={{ fontSize: 12, color: 'var(--ax-ink-muted)', padding: '12px 6px', textAlign: 'center', lineHeight: 1.55 }}>
              导入一次角色日志后会自动保存在这里，以后点选队伍即可直接排轴或测木桩。
            </div>
          ) : (
            savedTeams.map((team, idx) => {
              const isActive = team.id === activeTeamId;
              return (
                <div
                  key={team.id}
                  className={`ax-team-card-item ${isActive ? 'is-active' : ''}`}
                  onClick={() => selectSavedTeam(team.id)}
                  role="button"
                  tabIndex={0}
                  onKeyDown={(e) => {
                    if (e.key === 'Enter' || e.key === ' ') selectSavedTeam(team.id);
                  }}
                >
                  <div className="ax-team-card-top">
                    <span className="ax-team-idx">{idx + 1}</span>
                    <span className="ax-team-card-name" title={team.name}>
                      {team.name}
                    </span>
                    <button
                      type="button"
                      className="ax-team-del-btn"
                      title="从队伍列表移除"
                      onClick={(e) => {
                        e.stopPropagation();
                        deleteSavedTeam(team.id);
                      }}
                    >
                      <Trash2 size={12} />
                    </button>
                  </div>
                  <div className="ax-team-avatars-row">
                    {team.characters.slice(0, 4).map((ch) => (
                      <AvatarMedallion
                        key={ch.uid}
                        name={ch.name}
                        avatarId={ch.uid}
                        element={ch.element}
                        size={28}
                        eidolon={ch.eidolon}
                      />
                    ))}
                    <span className="ax-team-meta-tag">#{team.meta.stage_id}</span>
                  </div>
                </div>
              );
            })
          )}
        </div>

        {/* 仓库样本一键加入队伍 */}
        {samples.length > 0 && (
          <div style={{ borderTop: '1px dashed var(--ax-line)', paddingTop: 10, display: 'flex', flexDirection: 'column', gap: 6 }}>
            <span style={{ fontSize: 11.5, color: 'var(--ax-ink-muted)', fontWeight: 600 }}>
              从本地样本快速添加队伍
            </span>
            <select
              className="ax-input"
              style={{ fontSize: 12, padding: '6px 8px' }}
              defaultValue=""
              onChange={(e) => {
                if (e.target.value) {
                  void loadSampleLog(e.target.value);
                  e.target.value = '';
                }
              }}
            >
              <option value="">选择样本加入列表…</option>
              {samples.slice(0, 50).map((s) => (
                <option key={s.filename} value={s.filename}>
                  {s.team_names.length ? s.team_names.join('/') : s.filename} (#{s.stage_id})
                </option>
              ))}
            </select>
          </div>
        )}
      </aside>

      {/* 右侧主区：当前队伍配装 + 拖拽导入区 */}
      <div className="ax-teams-main">
        {/* 紧凑拖拽导入条 */}
        <section
          className={`ax-dropzone-compact ${dragOver ? 'is-dragover' : ''}`}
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
          <div style={{ display: 'flex', alignItems: 'center', gap: 10, minWidth: 0 }}>
            <span className="ax-dropzone-compact-icon">
              <UploadCloud size={18} />
            </span>
            <div style={{ minWidth: 0 }}>
              <strong style={{ fontSize: 13.5 }}>拖入或导入角色战斗日志 (.jsonl)</strong>
              <div style={{ fontSize: 12, color: 'var(--ax-ink-muted)' }}>
                导入后会自动存入左侧「队伍列表」，之后只需直接切换队伍，不必每次重复导入文件。
              </div>
            </div>
          </div>

          <div style={{ display: 'flex', flexWrap: 'wrap', gap: 7, alignItems: 'center' }}>
            <button
              type="button"
              className="ax-btn is-primary is-sm"
              disabled={loadingSession}
              onClick={() => logInputRef.current?.click()}
            >
              <FileJson size={13} />
              {loadingSession ? '解析中…' : '导入新队伍'}
            </button>
            <button
              type="button"
              className="ax-btn is-sm"
              onClick={() => dbInputRef.current?.click()}
              title="可选：导入 HoYoLAB / FreeSR 角色档案 JSON 补充遗器副词条明细"
            >
              <Database size={13} />
              {charDbFilename ? '已载入遗器档案' : '遗器档案 JSON'}
            </button>
            {!session && (
              <button type="button" className="ax-btn is-sm" onClick={loadDemoSession}>
                <Sparkles size={13} />
                加载演示队
              </button>
            )}
          </div>
        </section>

        {!session ? (
          <section className="ax-card" style={{ padding: '44px 24px', textAlign: 'center', display: 'flex', flexDirection: 'column', alignItems: 'center', gap: 12 }}>
            <div style={{ display: 'flex', gap: 8 }}>
              <AvatarMedallion name="长夜月" avatarId={1413} element="Ice" size={44} />
              <AvatarMedallion name="风堇" avatarId={1409} element="Wind" size={44} />
              <AvatarMedallion name="昔涟" avatarId={1415} element="Ice" size={44} />
              <AvatarMedallion name="流萤" avatarId={1310} element="Fire" size={44} />
            </div>
            <strong style={{ fontSize: 16 }}>选择一支队伍开始，或导入你的第一支队伍</strong>
            <span style={{ fontSize: 13, color: 'var(--ax-ink-muted)', maxWidth: 460 }}>
              从左侧列表点选已保存队伍，或直接从仓库样本下拉选择 / 拖入 `.jsonl` 战斗日志；队伍会永久保存在本地浏览器里。
            </span>
          </section>
        ) : (
          <>
            <section className="ax-card ax-summary-strip">
              <div style={{ display: 'flex', flexDirection: 'column', gap: 6, flex: 1, minWidth: 240 }}>
                <div style={{ display: 'flex', alignItems: 'center', gap: 8, flexWrap: 'wrap' }}>
                  {activeTeam ? (
                    <input
                      type="text"
                      className="ax-team-name-input"
                      value={activeTeam.name}
                      onChange={(e) => renameSavedTeam(activeTeam.id, e.target.value)}
                      title="点击修改队伍名称"
                    />
                  ) : (
                    <strong style={{ fontSize: 16 }}>
                      {session.characters.map((c) => c.name).join(' / ')}
                    </strong>
                  )}
                  <span className="ax-badge is-brand">
                    {session.meta.challenge_mode_label || challengeModeLabel(session.meta.challenge_mode)} ·{' '}
                    {session.meta.scoring_mode_label || scoringModeLabel(session.meta.scoring_mode)}
                  </span>
                </div>
                <div style={{ fontSize: 12, color: 'var(--ax-ink-muted)' }}>
                  默认关卡：{session.meta.stage_name} (#{session.meta.stage_id}) ·{' '}
                  {session.characters.length} 人队伍
                  {session.meta.final_av > 0 ? ` · 参考 ${session.meta.final_cycle}T / ${session.meta.final_av.toFixed(1)} AV` : ''}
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
                    {reconciling ? '校验中...' : '校验精度'}
                  </button>
                )}
                <button
                  type="button"
                  className="ax-btn is-sm"
                  disabled={!session.pre_battle_team.length}
                  onClick={() => navigate('sandbox')}
                >
                  <Target size={14} />
                  去木桩测试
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
                  手动排轴
                </button>
                <button type="button" className="ax-btn is-sm is-primary" onClick={() => navigate('timeline')}>
                  <Play size={14} />
                  去行动轴
                  <ArrowRight size={14} />
                </button>
              </div>
            </section>

            {reconcileReport && (
              <section
                className="ax-card"
                style={{
                  padding: '10px 14px',
                  borderColor: reconcileReport.passed ? 'var(--ax-teal)' : 'var(--ax-danger)',
                  background: reconcileReport.passed ? 'var(--ax-teal-soft)' : 'var(--ax-danger-soft)',
                  display: 'flex',
                  flexWrap: 'wrap',
                  alignItems: 'center',
                  justifyContent: 'space-between',
                  gap: 10,
                }}
              >
                <div style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
                  {reconcileReport.passed ? (
                    <CheckCircle2 size={16} color="var(--ax-teal)" />
                  ) : (
                    <ShieldAlert size={16} color="var(--ax-danger)" />
                  )}
                  <strong style={{ fontSize: 13 }}>
                    {reconcileReport.passed ? '实机伤害校验通过（误差 < 0.0001%）' : '实机伤害校验存在偏差'}
                  </strong>
                </div>
                <div style={{ display: 'flex', flexWrap: 'wrap', gap: 12, fontSize: 12, fontFamily: 'var(--ax-mono)' }}>
                  <span>总伤误差={((reconcileReport.total_err ?? 0) * 100).toFixed(6)}%</span>
                  <span>单动最大={((reconcileReport.max_turn_err ?? 0) * 100).toFixed(6)}%</span>
                  <span>回合={reconcileReport.turn_matched ?? 0}/{reconcileReport.turn_total ?? 0}</span>
                  <span>大招={reconcileReport.ult_matched ?? 0}/{reconcileReport.ult_total ?? 0}</span>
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
    </div>
  );
};
