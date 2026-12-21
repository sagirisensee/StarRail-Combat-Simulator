import React, { useState } from 'react';
import { ChevronDown, ChevronUp, ShieldCheck } from 'lucide-react';
import type { CharacterCard as CharacterCardType } from '../types';
import { AvatarMedallion } from './AvatarMedallion';
import { resolveElementIconUrl, resolvePathIconUrl } from '../lib/assets';

function fmtPct(v: number): string {
  return `${(v * 100).toFixed(1)}%`;
}

export const CharacterCard: React.FC<{ card: CharacterCardType }> = ({ card }) => {
  const [expanded, setExpanded] = useState(false);

  const primaryStats = [
    { label: '生命值', triple: card.stats.hp, digits: 0 },
    { label: '攻击力', triple: card.stats.atk, digits: 0 },
    { label: '防御力', triple: card.stats.def, digits: 0 },
    { label: '速度', triple: card.stats.spd, digits: 1 },
  ];

  return (
    <article className="ax-card ax-char-card">
      <div className="ax-char-head">
        <AvatarMedallion
          name={card.name}
          avatarId={card.uid}
          element={card.element}
          size={48}
          eidolon={card.eidolon}
        />
        <div className="ax-char-title">
            <div className="ax-char-name">
            <span>{card.name}</span>
            <span className="ax-ff-eido-pill">{card.eidolon} 魂</span>
            {card.enhanced && <span className="ax-badge is-brand">强化版</span>}
            <span className="ax-badge">Lv.{card.level}</span>
          </div>
          <div style={{ display: 'flex', flexWrap: 'wrap', alignItems: 'center', gap: 5, fontSize: 12, color: 'var(--ax-ink-muted)' }}>
            <span style={{ display: 'inline-flex', alignItems: 'center', gap: 3 }}>
              {resolveElementIconUrl(card.element) && (
                <img className="ax-inline-icon" src={resolveElementIconUrl(card.element)!} alt={card.element_cn} />
              )}
              {card.element_cn}
            </span>
            <span>·</span>
            <span style={{ display: 'inline-flex', alignItems: 'center', gap: 3 }}>
              {resolvePathIconUrl(card.path) && (
                <img className="ax-inline-icon is-path" src={resolvePathIconUrl(card.path)!} alt={card.path_cn} />
              )}
              {card.path_cn}
            </span>
            {card.light_cone && (
              <span>
                · {card.light_cone.name} <b>叠{card.light_cone.rank}</b>
              </span>
            )}
          </div>
        </div>
      </div>

      {card.relic_sets.length > 0 && (
        <div style={{ display: 'flex', flexWrap: 'wrap', gap: 6 }}>
          {card.relic_sets.map((rs, i) => (
            <span key={`${rs.id}-${i}`} className="ax-badge">
              {rs.name} ×{rs.count}
            </span>
          ))}
        </div>
      )}

      <div className="ax-stat-grid">
        {primaryStats.map((item) => (
          <div key={item.label} className="ax-stat-box">
            <div className="ax-stat-box-head">
              <span>{item.label}</span>
              <strong>{item.triple.total.toFixed(item.digits)}</strong>
            </div>
            <div className="ax-stat-split">
              白 {item.triple.base.toFixed(item.digits)} + <b>{item.triple.bonus.toFixed(item.digits)}</b>
            </div>
          </div>
        ))}
      </div>

      <div className="ax-sec-stats">
        <div className="ax-sec-stat">
          <span>暴击率</span>
          <strong>{fmtPct(card.stats.crit_rate)}</strong>
        </div>
        <div className="ax-sec-stat">
          <span>暴击伤害</span>
          <strong>{fmtPct(card.stats.crit_dmg)}</strong>
        </div>
        <div className="ax-sec-stat">
          <span>击破特攻</span>
          <strong>{fmtPct(card.stats.break_effect)}</strong>
        </div>
        <div className="ax-sec-stat">
          <span>充能效率</span>
          <strong>{fmtPct(card.stats.err)}</strong>
        </div>
        <div className="ax-sec-stat">
          <span>效果命中</span>
          <strong>{fmtPct(card.stats.ehr)}</strong>
        </div>
        <div className="ax-sec-stat">
          <span>属性增伤</span>
          <strong>{fmtPct(card.stats.dmg_boost)}</strong>
        </div>
        {card.stats.elation > 0 && (
          <div className="ax-sec-stat">
            <span>欢愉度</span>
            <strong>{fmtPct(card.stats.elation)}</strong>
          </div>
        )}
        {card.stats.outgoing_healing > 0 && (
          <div className="ax-sec-stat">
            <span>治疗加成</span>
            <strong>{fmtPct(card.stats.outgoing_healing)}</strong>
          </div>
        )}
      </div>

      {card.db_match && (
        <div style={{ borderTop: '1px solid var(--ax-line)', paddingTop: 8 }}>
          <button
            type="button"
            className="ax-btn is-ghost is-sm"
            style={{ width: '100%', justifyContent: 'space-between' }}
            onClick={() => setExpanded((v) => !v)}
          >
            <span style={{ display: 'inline-flex', alignItems: 'center', gap: 5 }}>
              <ShieldCheck size={14} color="var(--ax-teal)" />
              角色库遗器明细 ({card.db_match.profile_name}
              {card.db_match.substat_summary
                ? ` · ${card.db_match.substat_summary.total_rolls} 词条`
                : ''}
              )
            </span>
            {expanded ? <ChevronUp size={14} /> : <ChevronDown size={14} />}
          </button>
          {expanded && (
            <div style={{ display: 'flex', flexDirection: 'column', gap: 6, marginTop: 8, fontSize: 12 }}>
              {card.db_match.relics.map((rel) => (
                <div
                  key={rel.slot}
                  style={{
                    padding: '6px 8px',
                    borderRadius: 8,
                    background: 'var(--ax-surface-soft)',
                    border: '1px solid var(--ax-line)',
                  }}
                >
                  <div style={{ display: 'flex', justifyContent: 'space-between', fontWeight: 700 }}>
                    <span>{rel.set_name || rel.slot_name}</span>
                    <span>
                      {rel.main_affix_name}{' '}
                      {rel.is_main_pct ? `${(rel.main_affix_val * 100).toFixed(1)}%` : Math.round(rel.main_affix_val)}
                    </span>
                  </div>
                  <div style={{ color: 'var(--ax-ink-muted)', marginTop: 3, display: 'flex', flexWrap: 'wrap', gap: 6 }}>
                    {rel.sub_affixes.map((sub, si) => (
                      <span key={si} style={{ display: 'inline-flex', alignItems: 'center', gap: 3 }}>
                        {sub.name}
                        {sub.count ? (
                          <em
                            style={{
                              fontStyle: 'normal',
                              fontSize: 10,
                              fontWeight: 700,
                              padding: '0 4px',
                              borderRadius: 4,
                              background: 'var(--ax-rose-soft)',
                              color: 'var(--ax-rose)',
                            }}
                          >
                            »{sub.count}
                          </em>
                        ) : null}
                        {sub.value !== undefined
                          ? sub.is_pct
                            ? `+${(sub.value * 100).toFixed(1)}%`
                            : `+${sub.value.toFixed(1)}`
                          : ''}
                      </span>
                    ))}
                  </div>
                </div>
              ))}
            </div>
          )}
        </div>
      )}
    </article>
  );
};
