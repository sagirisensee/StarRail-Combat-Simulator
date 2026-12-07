import React, { useMemo, useState } from 'react';
import { Lock, Unlock, X } from 'lucide-react';
import type { MemberPlan, PlanLock, RotationPlan, TimelineAction, UltAnchor } from '../types';

const ULT_WINDOW_OPTIONS = [
  { value: '', label: '默认（立即插队）' },
  { value: 'battle_start', label: '开战瞬间 AV=0' },
  { value: 'wave_start', label: '新波次入场' },
  { value: 'turn_begin', label: '回合开始后 / 出招前' },
  { value: 'after_action', label: '动作结算后' },
  { value: 'after_ultimate', label: '某人终结技结算后' },
  { value: 'after_followup', label: '追击结算后' },
  { value: 'pre_turn_end', label: '回合结束前（Buff衰减前）' },
  { value: 'turn_end', label: '回合结束后' },
  { value: '__HOLD_NEVER__', label: '憋大保留不开' },
];

interface QuickActionPopoverProps {
  action: TimelineAction;
  plan: RotationPlan;
  teamNames: string[];
  enemyNames: string[];
  busy: boolean;
  onApplyPlan: (nextPlan: RotationPlan) => void;
  onLockHere: (lock: PlanLock) => void;
  onClose: () => void;
}

export const QuickActionPopover: React.FC<QuickActionPopoverProps> = ({
  action,
  plan,
  teamNames,
  enemyNames,
  busy,
  onApplyPlan,
  onLockHere,
  onClose,
}) => {
  const memberPlan = useMemo<MemberPlan>(() => {
    return (
      plan.members.find((m) => m.member === action.actor) ?? {
        member: action.actor,
        rotation: 'skill-every-3',
      }
    );
  }, [action.actor, plan.members]);

  const isUlt = action.is_ult;
  const turnIdx = action.turn_index_for_actor;
  const ultIdx = action.ult_index_for_actor;

  const initialChoice: 'skill' | 'basic' =
    action.action_type === 'BPSkill' ||
    action.action_type === 'Skill' ||
    action.action_type === '战技' ||
    action.action_type === '强化战技'
      ? 'skill'
      : 'basic';
  const [skillChoice, setSkillChoice] = useState<'skill' | 'basic'>(initialChoice);

  const initialTarget =
    (turnIdx && memberPlan.targets?.[String(turnIdx)]) ||
    (ultIdx && memberPlan.ult_targets?.[String(ultIdx)]) ||
    action.targets[0] ||
    'boss';
  const [target, setTarget] = useState<string>(initialTarget);

  const existingDelay = ultIdx ? memberPlan.ult_delays?.[String(ultIdx)] : undefined;
  const [ultWindow, setUltWindow] = useState<string>(
    existingDelay?.hold_never ? '__HOLD_NEVER__' : existingDelay?.window || '',
  );
  const [ultAnchorActor, setUltAnchorActor] = useState<string>(existingDelay?.actor || '');

  const targetChoices = useMemo(() => {
    const out = [
      { value: 'boss', label: '首领 (boss)' },
      { value: 'lowest_hp', label: '残血 (adds)' },
      ...enemyNames.map((n) => ({ value: n, label: `敌: ${n}` })),
      ...teamNames.map((n) => ({ value: n, label: `友: ${n}` })),
    ];
    const seen = new Set<string>();
    return out.filter((item) => {
      if (seen.has(item.value)) return false;
      seen.add(item.value);
      return true;
    });
  }, [enemyNames, teamNames]);

  const updateMemberPlan = (updater: (mp: MemberPlan) => MemberPlan): RotationPlan => {
    const exists = plan.members.some((m) => m.member === action.actor);
    const nextMembers = exists
      ? plan.members.map((m) => (m.member === action.actor ? updater({ ...m }) : m))
      : [...plan.members, updater({ member: action.actor, rotation: 'skill-every-3' })];
    return { ...plan, members: nextMembers };
  };

  const applySingleAction = () => {
    if (isUlt && ultIdx) {
      const nextPlan = updateMemberPlan((mp) => {
        const nextUltTargets = { ...(mp.ult_targets ?? {}) };
        if (target) nextUltTargets[String(ultIdx)] = target;
        const nextUltDelays: Record<string, UltAnchor> = { ...(mp.ult_delays ?? {}) };
        if (!ultWindow) {
          delete nextUltDelays[String(ultIdx)];
        } else if (ultWindow === '__HOLD_NEVER__') {
          nextUltDelays[String(ultIdx)] = { hold_never: true };
        } else {
          nextUltDelays[String(ultIdx)] = {
            window: ultWindow,
            actor: ultAnchorActor || undefined,
          };
        }
        return {
          ...mp,
          ult_targets: nextUltTargets,
          ult_delays: nextUltDelays,
        };
      });
      onApplyPlan(nextPlan);
      return;
    }

    if (turnIdx) {
      const nextPlan = updateMemberPlan((mp) => {
        const nextActions = { ...(mp.actions ?? {}), [String(turnIdx)]: skillChoice };
        const nextTargets = { ...(mp.targets ?? {}) };
        if (target) nextTargets[String(turnIdx)] = target;
        return { ...mp, actions: nextActions, targets: nextTargets };
      });
      onApplyPlan(nextPlan);
    }
  };

  const applyWholeCycle = () => {
    const nextPlan = updateMemberPlan((mp) => ({
      ...mp,
      rotation: skillChoice === 'skill' ? 'skill' : 'basic',
      actions: {},
      default_target: target || undefined,
    }));
    onApplyPlan(nextPlan);
  };

  const handleToggleLock = () => {
    const prevActions = { ...(plan.lock?.actions ?? {}) };
    const prevUlts = { ...(plan.lock?.ults ?? {}) };
    if (turnIdx) {
      const cur = prevActions[action.actor] ?? 0;
      if (cur >= turnIdx) {
        if (turnIdx <= 1) delete prevActions[action.actor];
        else prevActions[action.actor] = turnIdx - 1;
      } else {
        prevActions[action.actor] = turnIdx;
      }
    } else if (ultIdx) {
      const cur = prevUlts[action.actor] ?? 0;
      if (cur >= ultIdx) {
        if (ultIdx <= 1) delete prevUlts[action.actor];
        else prevUlts[action.actor] = ultIdx - 1;
      } else {
        prevUlts[action.actor] = ultIdx;
      }
    }
    onLockHere({ actions: prevActions, ults: prevUlts });
  };

  const isLocked = Boolean(
    (turnIdx && (plan.lock?.actions?.[action.actor] ?? 0) >= turnIdx) ||
      (ultIdx && (plan.lock?.ults?.[action.actor] ?? 0) >= ultIdx),
  );

  return (
    <div className="ax-quick-pop" onClick={(e) => e.stopPropagation()}>
      <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center', gap: 8 }}>
        <strong style={{ fontSize: 13 }}>
          快捷操作 · {action.actor} · {action.av.toFixed(1)} AV
          {turnIdx ? ` (第 ${turnIdx} 动)` : ultIdx ? ` (第 ${ultIdx} 大)` : ''}
        </strong>
        <button type="button" className="ax-btn is-ghost is-sm" onClick={onClose}>
          <X size={14} />
        </button>
      </div>

      {!isUlt && (
        <div className="ax-seg-switch">
          <button
            type="button"
            className={`ax-seg-btn ${skillChoice === 'skill' ? 'is-active' : ''}`}
            onClick={() => setSkillChoice('skill')}
          >
            战技 (E)
          </button>
          <button
            type="button"
            className={`ax-seg-btn ${skillChoice === 'basic' ? 'is-active' : ''}`}
            onClick={() => setSkillChoice('basic')}
          >
            普攻 (A)
          </button>
        </div>
      )}

      {isUlt && (
        <div style={{ display: 'grid', gridTemplateColumns: '1fr 1fr', gap: 8 }}>
          <label style={{ display: 'grid', gap: 4, fontSize: 12 }}>
            <span style={{ color: 'var(--ax-ink-muted)' }}>插大窗口</span>
            <select className="ax-select" value={ultWindow} onChange={(e) => setUltWindow(e.target.value)}>
              {ULT_WINDOW_OPTIONS.map((opt) => (
                <option key={opt.value} value={opt.value}>
                  {opt.label}
                </option>
              ))}
            </select>
          </label>
          <label style={{ display: 'grid', gap: 4, fontSize: 12 }}>
            <span style={{ color: 'var(--ax-ink-muted)' }}>锚定角色（可选）</span>
            <select
              className="ax-select"
              value={ultAnchorActor}
              disabled={!ultWindow || ultWindow === '__HOLD_NEVER__'}
              onChange={(e) => setUltAnchorActor(e.target.value)}
            >
              <option value="">任意触发者</option>
              <option value="boss">首领 (boss)</option>
              {teamNames.map((n) => (
                <option key={n} value={n}>
                  {n}
                </option>
              ))}
            </select>
          </label>
        </div>
      )}

      <div style={{ display: 'grid', gap: 6 }}>
        <span style={{ fontSize: 12, color: 'var(--ax-ink-muted)' }}>技能目标（按敌我单选自动适配）</span>
        <div className="ax-target-pills">
          {targetChoices.map((tc) => (
            <button
              key={tc.value}
              type="button"
              className={`ax-target-pill ${target === tc.value ? 'is-active' : ''}`}
              onClick={() => setTarget(tc.value)}
            >
              {tc.label}
            </button>
          ))}
        </div>
      </div>

      <div style={{ display: 'flex', flexWrap: 'wrap', justifyContent: 'space-between', gap: 8, paddingTop: 4 }}>
        <button type="button" className="ax-btn is-sm" onClick={handleToggleLock}>
          {isLocked ? <Unlock size={13} /> : <Lock size={13} />}
          {isLocked ? '取消前缀锁' : '锁死到此动 (PlanLock)'}
        </button>

        <div style={{ display: 'flex', gap: 6 }}>
          {!isUlt && (
            <button type="button" className="ax-btn is-sm" disabled={busy} onClick={applyWholeCycle}>
              应用全部循环
            </button>
          )}
          <button type="button" className="ax-btn is-sm is-primary" disabled={busy} onClick={applySingleAction}>
            {busy ? '重算中...' : '只改这一动并重算'}
          </button>
        </div>
      </div>
    </div>
  );
};
