import React, { useMemo, useState } from 'react';
import { AlertTriangle, ChevronDown, ChevronRight } from 'lucide-react';
import { formatDamageTypeCn } from '../lib/dict';
import type { RemainingEnemyInfo } from '../types';

export const MEMBER_SLOT_COLORS = ['#d5336c', '#9c4b82', '#c88b1e', '#0f8a6e', '#5b46e8'];

export interface DamageOverviewCardProps {
  totalDamage: number;
  finalAv: number;
  damageIn150Av?: number;
  peak150Av?: {
    damage: number;
    start_av: number;
    end_av: number;
  } | null;
  damageByOwner: Record<string, number>;
  hitsByOwner?: Record<string, number>;
  damageByType?: Record<string, number>;
  teamOrder?: string[];
  cleared?: boolean;
  remainingEnemies?: RemainingEnemyInfo[];
  title?: string;
}

function fmtWan(v: number): string {
  if (!Number.isFinite(v)) return '—';
  if (Math.abs(v) >= 10000) return `${(v / 10000).toFixed(1)} 万`;
  return Math.round(v).toLocaleString();
}

export const DamageOverviewCard: React.FC<DamageOverviewCardProps> = ({
  totalDamage,
  finalAv,
  damageIn150Av,
  peak150Av,
  damageByOwner,
  hitsByOwner,
  damageByType,
  teamOrder,
  cleared,
  remainingEnemies,
  title,
}) => {
  const [showCalc, setShowCalc] = useState(false);

  const dpav100 = finalAv > 1e-4 ? (totalDamage / finalAv) * 100 : 0;

  const ownerRows = useMemo(() => {
    const names = Array.from(
      new Set([...(teamOrder ?? []), ...Object.keys(damageByOwner)]),
    );
    const list = names.map((name, idx) => {
      const dmg = Math.max(0, damageByOwner[name] ?? 0);
      const hits = hitsByOwner?.[name] ?? 0;
      const share = totalDamage > 0 ? (dmg / totalDamage) * 100 : 0;
      return {
        name,
        dmg,
        hits,
        share,
        color: MEMBER_SLOT_COLORS[idx % MEMBER_SLOT_COLORS.length],
      };
    });
    return list;
  }, [damageByOwner, hitsByOwner, teamOrder, totalDamage]);

  const typeRows = useMemo(() => {
    if (!damageByType) return [];
    return Object.entries(damageByType)
      .filter(([, v]) => v > 0)
      .sort((a, b) => b[1] - a[1]);
  }, [damageByType]);

  const livingFiniteEnemies = useMemo(
    () =>
      (remainingEnemies ?? []).filter(
        (e) => !e.is_infinite_hp && e.current_hp > 0 && e.max_hp > 0,
      ),
    [remainingEnemies],
  );
  const totalRemainingHp = useMemo(
    () => livingFiniteEnemies.reduce((acc, e) => acc + e.current_hp, 0),
    [livingFiniteEnemies],
  );

  return (
    <section className="ax-ff-dmg-card">
      {title && <div className="ax-ff-dmg-title">{title}</div>}

      {cleared === false && livingFiniteEnemies.length > 0 && (
        <div className="ax-ff-timeout-banner">
          <div className="ax-ff-timeout-head">
            <AlertTriangle size={15} />
            <strong>没打完</strong>
            <span>
              到 {finalAv.toFixed(0)} AV 仍有敌人存活，当前剩余约{' '}
              <b>{fmtWan(totalRemainingHp)}</b> 点血量
            </span>
          </div>
          <div className="ax-ff-timeout-enemies">
            卡在：
            {livingFiniteEnemies.map((e, i) => (
              <span key={`${e.name}-${i}`} className="ax-ff-timeout-enemy">
                {e.name}
                {e.max_phase > 1 ? ` (第 ${e.phase}/${e.max_phase} 阶段)` : ''} 剩{' '}
                <b>{fmtWan(e.current_hp)}</b> / {fmtWan(e.max_hp)}
              </span>
            ))}
          </div>
        </div>
      )}

      <div className="ax-ff-dmg-kpis">
        <div className="ax-ff-dmg-kpi">
          <span className="ax-ff-dmg-label">总伤害</span>
          <strong className="ax-ff-dmg-val">{Math.round(totalDamage).toLocaleString()}</strong>
        </div>
        <div className="ax-ff-dmg-kpi">
          <span className="ax-ff-dmg-label">每 100 AV</span>
          <strong className="ax-ff-dmg-val">{Math.round(dpav100).toLocaleString()}</strong>
        </div>
        {typeof damageIn150Av === 'number' && damageIn150Av > 0 && (
          <div className="ax-ff-dmg-kpi">
            <span className="ax-ff-dmg-label">150 AV 内伤害</span>
            <strong className="ax-ff-dmg-val">{Math.round(damageIn150Av).toLocaleString()}</strong>
          </div>
        )}
      </div>

      {peak150Av && peak150Av.damage > 0 && (
        <div className="ax-ff-peak-line">
          <strong>最高爆发窗口</strong>
          <span className="ax-ff-peak-num">{Math.round(peak150Av.damage).toLocaleString()}</span>
          <span className="ax-ff-peak-range">
            {peak150Av.start_av.toFixed(1)}–{peak150Av.end_av.toFixed(1)} AV
          </span>
        </div>
      )}

      <div className="ax-ff-stack-bar" role="img" aria-label="角色伤害占比条">
        {ownerRows.map((row) =>
          row.share > 0 ? (
            <div
              key={row.name}
              className="ax-ff-stack-seg"
              style={{
                width: `${Math.max(row.share, 0.5)}%`,
                background: row.color,
              }}
              title={`${row.name}: ${Math.round(row.dmg).toLocaleString()} (${row.share.toFixed(1)}%)`}
            />
          ) : null,
        )}
      </div>

      <div className="ax-ff-member-rows">
        {ownerRows.map((row) => (
          <div key={row.name} className="ax-ff-member-row">
            <span className="ax-ff-member-name">
              <i className="ax-ff-dot" style={{ background: row.color }} />
              {row.name}
            </span>
            <span className="ax-ff-member-hits">
              {row.hits > 0 ? `${row.hits} 次` : ''}
            </span>
            <strong className="ax-ff-member-dmg">
              {Math.round(row.dmg).toLocaleString()}
            </strong>
            <span className="ax-ff-member-pct">{row.share.toFixed(1)}%</span>
          </div>
        ))}
      </div>

      {typeRows.length > 0 && (
        <div className="ax-ff-calc-details">
          <button
            type="button"
            className="ax-ff-calc-btn"
            onClick={() => setShowCalc((v) => !v)}
          >
            {showCalc ? <ChevronDown size={13} /> : <ChevronRight size={13} />}
            <span>怎么算的（伤害类型拆分）</span>
          </button>
          {showCalc && (
            <div className="ax-ff-type-grid">
              {typeRows.map(([typeKey, val]) => {
                const pct = totalDamage > 0 ? (val / totalDamage) * 100 : 0;
                return (
                  <div key={typeKey} className="ax-ff-type-item">
                    <span>{formatDamageTypeCn(typeKey)}</span>
                    <strong>{Math.round(val).toLocaleString()}</strong>
                    <small>{pct.toFixed(1)}%</small>
                  </div>
                );
              })}
            </div>
          )}
        </div>
      )}
    </section>
  );
};
