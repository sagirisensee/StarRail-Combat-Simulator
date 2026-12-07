import React from 'react';
import { ShieldAlert, X } from 'lucide-react';
import type { HitSensitivityReport } from '../types';

interface SensitivityModalProps {
  open: boolean;
  report: HitSensitivityReport | null;
  busy: boolean;
  onClose: () => void;
}

export const SensitivityModal: React.FC<SensitivityModalProps> = ({ open, report, busy, onClose }) => {
  if (!open) return null;

  return (
    <div className="ax-modal-backdrop" role="dialog" aria-modal="true" onClick={onClose}>
      <div className="ax-card ax-modal-card" onClick={(e) => e.stopPropagation()}>
        <div className="ax-modal-head">
          <div style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
            <ShieldAlert size={18} color="var(--ax-rose)" />
            <strong style={{ fontSize: 15 }}>受击目标敏感度评估</strong>
          </div>
          <button type="button" className="ax-btn is-sm" onClick={onClose} aria-label="关闭">
            <X size={14} />
          </button>
        </div>

        {busy && !report ? (
          <div style={{ padding: '24px 0', textAlign: 'center', fontSize: 13, color: 'var(--ax-ink-muted)' }}>
            正在并行检测各敌方攻击改打其他队友对通关轮次与 AV 的影响...
          </div>
        ) : !report ? (
          <div style={{ padding: '20px 0', fontSize: 13, color: 'var(--ax-ink-muted)' }}>
            暂无敏感度评估数据。
          </div>
        ) : (
          <div style={{ display: 'flex', flexDirection: 'column', gap: 10 }}>
            <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', fontSize: 13 }}>
              <span>共检测 {report.items.length} 次关键敌方受击点</span>
              <span className={`ax-badge ${report.high_risk_count > 0 ? 'is-bad' : 'is-good'}`}>
                高风险节点：{report.high_risk_count} 项
              </span>
            </div>

            <div className="ax-modal-list">
              {report.items.length === 0 ? (
                <div className="ax-reason-item">未检测到受击分叉敏感节点，本轴受击稳健性极高。</div>
              ) : (
                report.items.map((item) => (
                  <div key={item.hit_index} className="ax-reason-item">
                    <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center', gap: 8 }}>
                      <strong>
                        Hit#{item.hit_index} · {item.av.toFixed(1)} AV · {item.attacker_name} → {item.baseline_target}
                      </strong>
                      <span
                        className={`ax-badge ${
                          item.risk_level === 'high' ? 'is-bad' : item.risk_level === 'medium' ? 'is-warn' : 'is-good'
                        }`}
                      >
                        {item.risk_level === 'high' ? '高风险' : item.risk_level === 'medium' ? '中风险' : '稳定'}
                      </span>
                    </div>
                    <span style={{ fontSize: 12, color: 'var(--ax-ink-muted)' }}>
                      加权通关率 {(item.clear_rate_at_hit * 100).toFixed(1)}% · AV 波动 [{item.min_av_delta.toFixed(1)},{' '}
                      {item.max_av_delta.toFixed(1)}]
                    </span>
                  </div>
                ))
              )}
            </div>
          </div>
        )}
      </div>
    </div>
  );
};
