import React from 'react';
import { ArrowRight, CheckCircle2, Sparkles, X } from 'lucide-react';
import type { LogMeta, OptimizeResult, PlanDiffItem } from '../types';
import { AvatarMedallion } from './AvatarMedallion';

interface OptimizeDiffModalProps {
  open: boolean;
  result: OptimizeResult | null;
  originalMeta?: LogMeta | null;
  originalSourceLabel?: string;
  charElementByName: Record<string, string>;
  adopted: boolean;
  onClose: () => void;
  onViewOld: () => void;
  onViewNew: () => void;
  onAdopt: () => void;
}

const ROTATION_LABELS: Record<string, string> = {
  skill: '全战技 (E)',
  EEA: '两战一普 (EEA)',
  basic: '全普攻 (A)',
  'skill-every-2': '战普交替 (EA)',
  'skill-every-3': '一战两普 (EAA)',
  'basic-every-2': '普战交替 (AE)',
  'basic-every-3': '普战普 (AEA)',
};

const AIM_LABELS: Record<string, string> = {
  boss: '优先首领（无首领居中）',
  center: '居中扩散',
  adds: '优先清杂（最低血）',
  unbroken: '优先未破韧',
  broken: '优先已破韧',
  highest_hp: '最高血量',
  lowest_hp: '最低血量',
  left: '敌方最左',
  right: '敌方最右',
};

function formatTargetSpecText(value: string): string {
  const trimmed = value.trim();
  if (!trimmed) return value;
  if (AIM_LABELS[trimmed]) return AIM_LABELS[trimmed];
  const slotMatch = trimmed.match(/^slot:(\d+)$/i);
  if (slotMatch) return `敌方 ${Number(slotMatch[1]) + 1} 号位`;
  const allyMatch = trimmed.match(/^ally:(.+)$/i);
  if (allyMatch) return allyMatch[1].trim();
  return trimmed;
}

function formatUltAnchorText(raw: string): string {
  const s = raw.trim();
  if (s === '保留不开') return '保留不开（憋大）';
  let waveSuffix = '';
  let body = s;
  const waveTrail = body.match(/\s+Wave(\d+)$/i);
  if (waveTrail) {
    waveSuffix = `（第 ${waveTrail[1]} 波）`;
    body = body.slice(0, waveTrail.index).trim();
  }
  const waveOnly = body.match(/^wave_start$/i);
  if (waveOnly && waveTrail) {
    return `进入第 ${waveTrail[1]} 波瞬间施放`;
  }
  if (/^battle_start$/i.test(body)) return '开战瞬间 AV=0 施放';

  const m = body.match(/^(\S+)(?:\s+@\s+(.+?))?(?:\s+第(\d+)(大|动))?$/);
  if (!m) return `${s}`;
  const win = m[1].toLowerCase();
  const actor = m[2]?.trim();
  const num = m[3];
  const actorLabel = actor === 'boss' ? '敌方首领' : actor;

  if (win === 'after_ultimate') {
    const core = actorLabel
      ? num
        ? `${actorLabel} 第 ${num} 次大招后施放`
        : `${actorLabel} 终结技后施放`
      : '前序终结技结束后施放';
    return `${core}${waveSuffix}`;
  }
  if (win === 'turn_end') {
    const core = actorLabel
      ? num
        ? `${actorLabel} 第 ${num} 动结束后施放`
        : `${actorLabel} 回合结束后施放`
      : '回合结束后施放';
    return `${core}${waveSuffix}`;
  }
  if (win === 'pre_turn_end') {
    const core = actorLabel
      ? num
        ? `${actorLabel} 第 ${num} 动结束前施放`
        : `${actorLabel} 回合结束前施放`
      : '回合结束前施放';
    return `${core}${waveSuffix}`;
  }
  if (win === 'after_action') {
    const core = actorLabel
      ? num
        ? `${actorLabel} 第 ${num} 动结算后施放`
        : `${actorLabel} 行动结算后施放`
      : '动作结算后施放';
    return `${core}${waveSuffix}`;
  }
  if (win === 'turn_begin') {
    const core = actorLabel
      ? num
        ? `${actorLabel} 第 ${num} 动出招前施放`
        : `${actorLabel} 回合出招前施放`
      : '当前回合出招前施放';
    return `${core}${waveSuffix}`;
  }
  return `${s}`;
}

function formatDiffLabel(item: PlanDiffItem): string {
  return item.label.replace(/延大锚点$/, '释放时机');
}

function formatDiffValue(item: PlanDiffItem, value: string | null, side: 'before' | 'after'): string {
  const f = item.field;
  if (value === null || value === undefined || value === '') {
    if (f.startsWith('ult_delays.')) {
      return side === 'before' ? '默认（亮大即放）' : '取消延大（亮大即放）';
    }
    return side === 'before' ? '默认' : '恢复默认';
  }
  if (f === 'rotation') {
    return ROTATION_LABELS[value] ?? value;
  }
  if (f.startsWith('actions.')) {
    if (value === 'skill') return '战技';
    if (value === 'basic') return '普攻';
    return value;
  }
  if (
    f === 'aim' ||
    f === 'default_target' ||
    f.startsWith('targets.') ||
    f.startsWith('ult_targets.')
  ) {
    return formatTargetSpecText(value);
  }
  if (f.startsWith('ult_delays.')) {
    return formatUltAnchorText(value);
  }
  return value;
}

export const OptimizeDiffModal: React.FC<OptimizeDiffModalProps> = ({
  open,
  result,
  originalMeta,
  originalSourceLabel,
  charElementByName,
  adopted,
  onClose,
  onViewOld,
  onViewNew,
  onAdopt,
}) => {
  if (!open || !result) return null;

  const base = result.baseline_outcome;
  const opt = result.optimized_outcome;
  const diffs = result.plan_diffs ?? [];
  const leftCleared = originalMeta ? (originalMeta.cleared ?? true) : base.cleared;
  const leftCycle = originalMeta ? originalMeta.final_cycle : base.final_cycle;
  const leftAv = originalMeta ? originalMeta.final_av : base.final_av;
  const leftFinalWaveAv = originalMeta ? originalMeta.final_wave_av : base.final_wave_av;
  const leftDamage = originalMeta ? originalMeta.total_damage : base.total_damage;
  const leftRemainingHpShare = originalMeta ? originalMeta.remaining_hp_share : base.remaining_hp_share;
  const leftDownedCount = originalMeta ? (originalMeta.downed_count ?? 0) : base.downed_count;
  const dmgDeltaPct =
    leftDamage > 0 ? ((opt.total_damage - leftDamage) / leftDamage) * 100 : null;
  const isMoc = result.scoring_mode === 'moc_cycle';

  return (
    <div className="ax-modal-backdrop" role="dialog" aria-modal="true" onClick={onClose}>
      <div
        className="ax-card ax-modal-card"
        style={{ width: 'min(640px, 100%)' }}
        onClick={(e) => e.stopPropagation()}
      >
        <div className="ax-modal-head">
          <div style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
            <Sparkles size={18} color="var(--ax-rose)" />
            <strong style={{ fontSize: 15 }}>老轴 vs 新轴 改动对比</strong>
          </div>
          <button type="button" className="ax-btn is-sm" onClick={onClose} aria-label="关闭">
            <X size={14} />
          </button>
        </div>

        {/* 双轴战绩对比卡片 */}
        <div className="ax-diff-grid">
          <div className="ax-diff-cell" style={{ display: 'flex', flexDirection: 'column', gap: 4 }}>
            <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 6 }}>
              <strong style={{ fontSize: 13 }}>老轴（{originalSourceLabel || '原轴'}）</strong>
              <span className={`ax-badge ${leftCleared ? 'is-good' : 'is-warn'}`}>
                {leftCleared ? '成功通关' : '未通关'}
              </span>
            </div>
            <div style={{ fontSize: 13, fontWeight: 700 }}>
              {leftCycle}T / {leftAv.toFixed(1)} AV
              {isMoc && leftFinalWaveAv !== undefined ? ` · 末波 ${leftFinalWaveAv.toFixed(1)} AV` : ''}
            </div>
            <div style={{ fontSize: 12, color: 'var(--ax-ink-muted)' }}>
              总伤 {Math.round(leftDamage).toLocaleString()}
              {!leftCleared && leftRemainingHpShare !== undefined
                ? ` · 敌方残血 ${(leftRemainingHpShare * 100).toFixed(1)}%`
                : ''}
              {leftDownedCount > 0 ? ` · 减员 ${leftDownedCount} 人` : ''}
            </div>
          </div>

          <div
            className="ax-diff-cell"
            style={{
              display: 'flex',
              flexDirection: 'column',
              gap: 4,
              borderColor: 'var(--ax-rose)',
              background: 'var(--ax-rose-soft)',
            }}
          >
            <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 6 }}>
              <strong style={{ fontSize: 13 }}>新轴（自动优化）</strong>
              <span className={`ax-badge ${opt.cleared ? 'is-good' : 'is-warn'}`}>
                {opt.cleared ? '成功通关' : '未通关'}
              </span>
            </div>
            <div style={{ fontSize: 13, fontWeight: 700 }}>
              {opt.final_cycle}T / {opt.final_av.toFixed(1)} AV
              {isMoc && opt.final_wave_av !== undefined ? ` · 末波 ${opt.final_wave_av.toFixed(1)} AV` : ''}
            </div>
            <div style={{ fontSize: 12, color: 'var(--ax-ink-muted)' }}>
              总伤 {Math.round(opt.total_damage).toLocaleString()}
              {dmgDeltaPct !== null && Math.abs(dmgDeltaPct) >= 0.1
                ? ` (${dmgDeltaPct > 0 ? '+' : ''}${dmgDeltaPct.toFixed(1)}%)`
                : ''}
              {!opt.cleared ? ` · 敌方残血 ${(opt.remaining_hp_share * 100).toFixed(1)}%` : ''}
              {opt.downed_count > 0 ? ` · 减员 ${opt.downed_count} 人` : ''}
            </div>
          </div>
        </div>

        {/* 具体改动列表 */}
        <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', fontSize: 13 }}>
          <strong>具体排轴改动（{diffs.length} 项）</strong>
          {result.summary?.headline && (
            <span
              style={{
                fontSize: 12,
                color:
                  result.summary.status === 'not_better'
                    ? 'var(--ax-rose)'
                    : result.summary.status === 'improved'
                      ? 'var(--ax-teal)'
                      : 'var(--ax-ink-muted)',
                fontWeight: 600,
              }}
            >
              {result.summary.headline}
            </span>
          )}
        </div>

        <div className="ax-modal-list">
          {diffs.length === 0 ? (
            <div className="ax-reason-item">
              {result.summary?.detail || '操作方案未发生变更，当前方案已接近本轮搜轴局部最优。'}
            </div>
          ) : (
            diffs.map((item, idx) => {
              const el = charElementByName[item.member];
              const beforeText = formatDiffValue(item, item.before, 'before');
              const afterText = formatDiffValue(item, item.after, 'after');
              return (
                <div key={`${item.member}-${item.field}-${idx}`} className="ax-reason-item" style={{ gap: 6 }}>
                  <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 8 }}>
                    <div style={{ display: 'flex', alignItems: 'center', gap: 6 }}>
                      {el && <AvatarMedallion name={item.member} element={el} size={20} />}
                      <strong>{item.member}</strong>
                      <span style={{ color: 'var(--ax-ink-muted)' }}>· {formatDiffLabel(item)}</span>
                    </div>
                    <span
                      className={`ax-badge ${
                        item.kind === 'added' ? 'is-good' : item.kind === 'removed' ? 'is-warn' : 'is-brand'
                      }`}
                    >
                      {item.kind === 'added' ? '新增' : item.kind === 'removed' ? '取消' : '调整'}
                    </span>
                  </div>
                  <div
                    style={{
                      display: 'flex',
                      alignItems: 'center',
                      gap: 8,
                      flexWrap: 'wrap',
                      fontSize: 12.5,
                    }}
                  >
                    <span style={{ color: 'var(--ax-ink-muted)' }}>{beforeText}</span>
                    <ArrowRight size={12} style={{ color: 'var(--ax-ink-muted)', flexShrink: 0 }} />
                    <strong style={{ color: 'var(--ax-ink)' }}>{afterText}</strong>
                  </div>
                </div>
              );
            })
          )}
        </div>

        <div style={{ display: 'flex', justifyContent: 'flex-end', gap: 8, flexWrap: 'wrap' }}>
          <button type="button" className="ax-btn is-sm" onClick={onViewOld}>
            查看老轴
          </button>
          <button type="button" className="ax-btn is-sm" onClick={onViewNew}>
            查看新轴
          </button>
          {!adopted && (
            <button type="button" className="ax-btn is-sm is-primary" onClick={onAdopt}>
              <CheckCircle2 size={13} />
              采纳新轴
            </button>
          )}
          <button type="button" className="ax-btn is-sm" onClick={onClose}>
            关闭
          </button>
        </div>
      </div>
    </div>
  );
};
