import React, { useMemo, useState } from 'react';
import { ChevronDown, ChevronRight, Lock, Unlock } from 'lucide-react';
import {
  elementColor,
  formatActionTarget,
  formatDamageTypeCn,
  resolveSkillType,
} from '../lib/dict';
import type {
  ActionAllySnapshot,
  CharacterCard,
  MemberPlan,
  PlanLock,
  RotationPlan,
  TimelineAction,
  UltAnchor,
} from '../types';
import { AvatarMedallion } from './AvatarMedallion';

export type InspectorTab = 'log' | 'state';

interface ActionInspectorPanelProps {
  action: TimelineAction | null;
  timeline: TimelineAction[];
  plan: RotationPlan;
  characters: CharacterCard[];
  enemyNames: string[];
  damageByOwner: Record<string, number>;
  damageByType: Record<string, number>;
  ultTimingLabel?: string;
  canEdit: boolean;
  canManualJump: boolean;
  manualJumpHint?: string;
  simulating: boolean;
  backendOk: boolean;
  hasPreBattleTeam: boolean;
  tab: InspectorTab;
  onTabChange: (tab: InspectorTab) => void;
  onApplyPlan: (nextPlan: RotationPlan) => void;
  onLockHere: (nextLock: PlanLock) => void;
  onJumpToManual: (seq: number) => void;
  onRecalculateVm?: () => void;
}

function isOperableNode(item: TimelineAction): boolean {
  if (typeof item.operable === 'boolean') return item.operable;
  return item.side === 'ally' && Boolean(item.turn_index_for_actor || item.ult_index_for_actor);
}

function cleanDisplayActor(item: TimelineAction): string {
  if (item.actor === '__LEVEL__') return '关卡机制';
  if (item.actor.startsWith('BattleEvent_')) return item.is_aha ? '阿哈时刻' : '场地机制';
  return item.actor;
}

function formatAnchorDescription(anchor: UltAnchor): string {
  if (anchor.hold_never) return '保留不开（憋大）';
  const w = anchor.window || '';
  if (w === 'battle_start') return '开战瞬间 AV=0 施放';
  if (w === 'wave_start') return `进入第 ${anchor.wave ?? 2} 波瞬间施放`;
  const waveSuffix = anchor.wave ? `（第 ${anchor.wave} 波）` : '';
  if (w === 'turn_begin') {
    const core = anchor.actor ? `${anchor.actor} 第 ${anchor.action ?? 1} 动出招前施放` : '当前回合出招前施放';
    return `${core}${waveSuffix}`;
  }
  if (w === 'after_action') {
    const core =
      anchor.actor === 'boss'
        ? '敌方首领行动结束后施放'
        : anchor.actor
          ? `${anchor.actor} 第 ${anchor.action ?? 1} 动结算后施放`
          : '动作结算后施放';
    return `${core}${waveSuffix}`;
  }
  if (w === 'after_ultimate') {
    const core = anchor.actor ? `${anchor.actor} 第 ${anchor.action ?? 1} 次大后施放` : '前序终结技结束后施放';
    return `${core}${waveSuffix}`;
  }
  if (w === 'pre_turn_end') {
    const core = anchor.actor ? `${anchor.actor} 第 ${anchor.action ?? 1} 动结束前施放` : '回合结束前施放';
    return `${core}${waveSuffix}`;
  }
  if (w === 'turn_end') {
    const core = anchor.actor ? `${anchor.actor} 第 ${anchor.action ?? 1} 动结束后施放` : '回合结束后施放';
    return `${core}${waveSuffix}`;
  }
  return `自定义锚点施放${waveSuffix}`;
}

const EnergyLiquidOrb: React.FC<{ energy: number; maxEnergy: number; element?: string; size?: number }> = ({
  energy,
  maxEnergy,
  element,
  size = 44,
}) => {
  const ratio = maxEnergy > 0 ? Math.max(0, Math.min(1, energy / maxEnergy)) : 0;
  const isFull = maxEnergy > 0 && energy >= maxEnergy - 0.2;
  const clipId = React.useId();
  const fillY = 100 - ratio * 100;
  const color = elementColor(element);
  return (
    <svg
      className={`ax-bf-energy-svg ${isFull ? 'is-full' : ''}`}
      width={size}
      height={size}
      viewBox="0 0 100 100"
      aria-label={`能量 ${Math.round(energy)}/${Math.round(maxEnergy)}`}
    >
      <defs>
        <clipPath id={clipId}>
          <circle cx="50" cy="50" r="44" />
        </clipPath>
      </defs>
      <circle cx="50" cy="50" r="45" fill="#f3eff2" stroke={isFull ? '#d4a017' : '#ddd4dc'} strokeWidth={isFull ? 5 : 3} />
      <g clipPath={`url(#${clipId})`}>
        <rect x="0" y={fillY} width="100" height={100 - fillY + 2} fill={color} fillOpacity={0.34} />
        <line x1="4" y1={fillY} x2="96" y2={fillY} stroke={color} strokeOpacity={0.65} strokeWidth="2.5" />
      </g>
    </svg>
  );
};

export const ActionInspectorPanel: React.FC<ActionInspectorPanelProps> = ({
  action,
  timeline,
  plan,
  characters,
  enemyNames,
  damageByOwner,
  damageByType,
  ultTimingLabel,
  canEdit,
  canManualJump,
  manualJumpHint,
  simulating,
  backendOk,
  hasPreBattleTeam,
  tab,
  onTabChange,
  onApplyPlan,
  onLockHere,
  onJumpToManual,
  onRecalculateVm,
}) => {
  const [pickingTarget, setPickingTarget] = useState(false);
  const [calcExpanded, setCalcExpanded] = useState(false);
  const [expandedUnitBuffs, setExpandedUnitBuffs] = useState<string | null>(null);

  const charMap = useMemo(() => {
    const map: Record<string, CharacterCard> = {};
    for (const c of characters) map[c.name] = c;
    return map;
  }, [characters]);

  const teamNames = useMemo(() => characters.map((c) => c.name), [characters]);

  const getOrCreateMemberPlan = (memberName: string): MemberPlan => {
    return (
      plan.members.find((m) => m.member === memberName) ?? {
        member: memberName,
        rotation: 'skill-every-3',
      }
    );
  };

  const updateMemberPlan = (memberName: string, updater: (mp: MemberPlan) => MemberPlan): RotationPlan => {
    const exists = plan.members.some((m) => m.member === memberName);
    const nextMembers = exists
      ? plan.members.map((m) => (m.member === memberName ? updater({ ...m }) : m))
      : [...plan.members, updater({ member: memberName, rotation: 'skill-every-3' })];
    return { ...plan, members: nextMembers };
  };

  const nextUltIndexByMember = useMemo(() => {
    const out: Record<string, number> = {};
    if (!action) return out;
    for (const nm of teamNames) {
      let seen = 0;
      for (const row of timeline) {
        if (row.seq >= action.seq) break;
        if (row.actor === nm && row.ult_index_for_actor) seen += 1;
      }
      out[nm] = seen + 1;
    }
    return out;
  }, [action, teamNames, timeline]);

  const hasMultiWave = useMemo(() => timeline.some((a) => a.wave > 1), [timeline]);

  const ownerEntries = useMemo(() => Object.entries(damageByOwner).sort((a, b) => b[1] - a[1]), [damageByOwner]);
  const ownerTotal = Math.max(1, ownerEntries.reduce((acc, [, v]) => acc + v, 0));

  const targetInfo = useMemo(
    () => (action ? formatActionTarget(action, teamNames) : null),
    [action, teamNames],
  );

  const targetChoices = useMemo(() => {
    if (!action || !targetInfo) return [] as Array<{ value: string; label: string; isAlly: boolean }>;
    if (targetInfo.isAllyTarget) {
      return teamNames.map((n) => ({ value: n, label: n, isAlly: true }));
    }
    const list: Array<{ value: string; label: string; isAlly: boolean }> = [
      { value: 'boss', label: '首领 (boss)', isAlly: false },
      { value: 'lowest_hp', label: '残血 (adds)', isAlly: false },
      ...enemyNames.map((n) => ({ value: n, label: n, isAlly: false })),
    ];
    for (const t of action.targets) {
      if (t && t !== '全队' && t !== '全体' && !list.some((x) => x.value === t)) {
        list.push({ value: t, label: t, isAlly: false });
      }
    }
    return list;
  }, [action, enemyNames, targetInfo, teamNames]);

  const stateAfter = action?.state_after ?? null;
  const selectedAllyForBuffs: ActionAllySnapshot | null = useMemo(() => {
    if (!expandedUnitBuffs || !stateAfter) return null;
    return stateAfter.allies.find((a) => a.name === expandedUnitBuffs) ?? null;
  }, [expandedUnitBuffs, stateAfter]);

  React.useEffect(() => {
    setPickingTarget(false);
  }, [action?.seq]);

  const renderPanelTabs = () => (
    <div className="ax-ff-tabs">
      <button
        type="button"
        className={`ax-ff-tab ${tab === 'log' ? 'is-active' : ''}`}
        onClick={() => onTabChange('log')}
      >
        战斗日志
      </button>
      <button
        type="button"
        className={`ax-ff-tab ${tab === 'state' ? 'is-active' : ''}`}
        onClick={() => onTabChange('state')}
      >
        战场状态
      </button>
    </div>
  );

  if (!action || !targetInfo) {
    return (
      <aside className="ax-card ax-inspector">
        {renderPanelTabs()}
        <div style={{ padding: 18, fontSize: 13, color: 'var(--ax-ink-muted)' }}>
          请先在左侧行动轴中点击任意一动节点查看详细日志与战场状态。
        </div>
      </aside>
    );
  }

  const skillType = resolveSkillType(action);
  const skillTypeLabel = skillType?.label || (action.is_ult ? '终结技' : '行动');
  const displayName = cleanDisplayActor(action);
  const actorChar = charMap[action.actor];
  const operable = isOperableNode(action);
  const turnIdx = action.turn_index_for_actor;
  const ultIdx = action.ult_index_for_actor;
  const actorPlan = getOrCreateMemberPlan(action.actor);

  const isCurrentActionSkill =
    action.action_type === 'BPSkill' ||
    action.action_type === 'Skill' ||
    action.action_type === '战技' ||
    action.action_type === '强化战技' ||
    skillType?.tone === 'skill';

  const isLocked = Boolean(
    (turnIdx && (plan.lock?.actions?.[action.actor] ?? 0) >= turnIdx) ||
      (ultIdx && (plan.lock?.ults?.[action.actor] ?? 0) >= ultIdx),
  );

  const currentUltAnchor = ultIdx ? actorPlan.ult_delays?.[String(ultIdx)] : undefined;

  const currentTargetOverride =
    (turnIdx ? actorPlan.targets?.[String(turnIdx)] : undefined) ||
    (ultIdx ? actorPlan.ult_targets?.[String(ultIdx)] : undefined) ||
    targetInfo.primaryTarget ||
    '';

  const handleSwitchTarget = (nextTarget: string) => {
    setPickingTarget(false);
    if (!nextTarget) return;
    if (ultIdx) {
      const nextPlan = updateMemberPlan(action.actor, (mp) => ({
        ...mp,
        ult_targets: { ...(mp.ult_targets ?? {}), [String(ultIdx)]: nextTarget },
      }));
      onApplyPlan(nextPlan);
      return;
    }
    if (turnIdx) {
      const nextPlan = updateMemberPlan(action.actor, (mp) => ({
        ...mp,
        targets: { ...(mp.targets ?? {}), [String(turnIdx)]: nextTarget },
      }));
      onApplyPlan(nextPlan);
    }
  };

  const handleSwitchTurnSkill = (choice: 'skill' | 'basic') => {
    if (!turnIdx) return;
    const nextPlan = updateMemberPlan(action.actor, (mp) => ({
      ...mp,
      actions: { ...(mp.actions ?? {}), [String(turnIdx)]: choice },
    }));
    onApplyPlan(nextPlan);
  };

  const handleTogglePreTurnUlt = (mateName: string) => {
    if (!turnIdx) return;
    const nextIdx = nextUltIndexByMember[mateName] ?? 1;
    const mpExisting = getOrCreateMemberPlan(mateName);
    const curAnchor = mpExisting.ult_delays?.[String(nextIdx)];
    const isMatched =
      curAnchor?.window === 'turn_begin' &&
      curAnchor.actor === action.actor &&
      Number(curAnchor.action ?? 0) === turnIdx;

    const nextPlan = updateMemberPlan(mateName, (mp) => {
      const nextDelays: Record<string, UltAnchor> = { ...(mp.ult_delays ?? {}) };
      if (isMatched) {
        delete nextDelays[String(nextIdx)];
      } else {
        nextDelays[String(nextIdx)] = {
          window: 'turn_begin',
          actor: action.actor,
          action: turnIdx,
        };
      }
      return { ...mp, ult_delays: nextDelays };
    });
    onApplyPlan(nextPlan);
  };

  const handleSetUltAnchor = (anchor: UltAnchor | null) => {
    if (!ultIdx) return;
    const nextPlan = updateMemberPlan(action.actor, (mp) => {
      const nextDelays: Record<string, UltAnchor> = { ...(mp.ult_delays ?? {}) };
      if (!anchor) {
        delete nextDelays[String(ultIdx)];
      } else {
        nextDelays[String(ultIdx)] = anchor;
      }
      return { ...mp, ult_delays: nextDelays };
    });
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
    const nextLock: PlanLock | undefined =
      Object.keys(prevActions).length || Object.keys(prevUlts).length
        ? {
            actions: Object.keys(prevActions).length ? prevActions : undefined,
            ults: Object.keys(prevUlts).length ? prevUlts : undefined,
          }
        : undefined;
    onLockHere(nextLock ?? {});
  };

  const energyChanges = action.energy_changes ?? [];
  const dmgByTarget = Object.entries(action.damage_by_target ?? {}).sort((a, b) => b[1] - a[1]);
  const dmgByType = Object.entries(action.damage_by_type ?? {}).sort((a, b) => b[1] - a[1]);
  const spDelta = Number(action.sp_delta ?? 0);
  const healTotal = Number(action.heal_total ?? 0);
  const shieldTotal = Number(action.shield_total ?? 0);

  const calcDetailCount =
    dmgByTarget.length +
    dmgByType.length +
    energyChanges.length +
    (spDelta !== 0 ? 1 : 0) +
    (healTotal > 0 ? 1 : 0) +
    (shieldTotal > 0 ? 1 : 0) +
    (currentUltAnchor || ultTimingLabel ? 1 : 0);

  const mainAllies = (stateAfter?.allies ?? []).filter((a) => !a.is_memosprite);
  const memosprites = (stateAfter?.allies ?? []).filter((a) => a.is_memosprite);

  return (
    <aside className="ax-card ax-inspector">
      {renderPanelTabs()}

      {tab === 'log' && (
        <div className="ax-ff-log">
          {/* 1) 行动角色头部 */}
          <div className="ax-ff-head">
            <div className="ax-ff-head-left">
              <AvatarMedallion
                name={action.actor}
                element={actorChar?.element}
                size={44}
                square={action.is_enemy || action.is_aha}
                ultReady={action.is_ult}
              />
              <div>
                <div className="ax-ff-actor-name">{displayName}</div>
                <div className="ax-ff-actor-meta">
                  {action.av.toFixed(1)} AV · 第 {action.cycle + 1} 轮 · {skillTypeLabel}
                  {hasMultiWave ? ` · 第 ${action.wave} 波` : ''}
                </div>
              </div>
            </div>
            <button
              type="button"
              className="ax-btn is-sm"
              disabled={!backendOk || !canManualJump || simulating}
              title={manualJumpHint}
              onClick={() => onJumpToManual(action.seq)}
            >
              从这里去手动排轴
            </button>
          </div>

          {/* 2) 这一动之后（柔粉摘要卡） */}
          <div className="ax-ff-section-label">
            <strong>这一动之后</strong>
            <span>按结果汇总</span>
          </div>
          <div className="ax-ff-summary-box">
            {energyChanges.map((ec) => {
              const sign = ec.delta > 0 ? `+${ec.delta}` : `${ec.delta}`;
              return (
                <div key={`${ec.actor}-${ec.before}-${ec.after}`} className="ax-ff-sum-row">
                  <strong className="ax-ff-sum-actor">{ec.actor}</strong>
                  <span>
                    能量 {ec.before.toFixed(0)} → {ec.after.toFixed(0)}{' '}
                    <span className={ec.delta >= 0 ? 'ax-ff-delta-pos' : 'ax-ff-delta-neg'}>({sign})</span>
                  </span>
                </div>
              );
            })}

            {(spDelta !== 0 || action.sp_after !== null) && (
              <div className="ax-ff-sum-row">
                <strong className="ax-ff-sum-actor">资源</strong>
                <span>
                  {spDelta !== 0 ? (
                    <>
                      战技点{' '}
                      <strong className={spDelta > 0 ? 'ax-ff-delta-pos' : 'ax-ff-delta-neg'}>
                        {spDelta > 0 ? `+${spDelta}` : spDelta}
                      </strong>
                      {action.sp_after !== null ? `（剩余 ${action.sp_after} 点）` : ''}
                    </>
                  ) : (
                    <>当前战技点 {action.sp_after}</>
                  )}
                </span>
              </div>
            )}

            {action.damage > 0 && (
              <div className="ax-ff-sum-row">
                <strong className="ax-ff-sum-actor">伤害</strong>
                <span>
                  总计 <strong style={{ fontFamily: 'var(--ax-mono)' }}>{Math.round(action.damage).toLocaleString()}</strong>
                  {dmgByTarget.length > 1 ? `（命中 ${dmgByTarget.length} 个目标）` : ''}
                </span>
              </div>
            )}

            {healTotal > 0 && (
              <div className="ax-ff-sum-row">
                <strong className="ax-ff-sum-actor">治疗</strong>
                <span className="ax-ff-delta-pos">+{Math.round(healTotal).toLocaleString()}</span>
              </div>
            )}

            {shieldTotal > 0 && (
              <div className="ax-ff-sum-row">
                <strong className="ax-ff-sum-actor">护盾</strong>
                <span>+{Math.round(shieldTotal).toLocaleString()}</span>
              </div>
            )}

            {energyChanges.length === 0 && spDelta === 0 && action.sp_after === null && action.damage <= 0 && healTotal <= 0 && shieldTotal <= 0 && (
              <div className="ax-ff-sum-row">
                <strong className="ax-ff-sum-actor">{displayName}</strong>
                <span>
                  施放 {action.skill_name}
                  {action.note ? `（${action.note}）` : ' 结算完毕'}
                </span>
              </div>
            )}
          </div>

          {/* 3) 这一动（内联目标与快捷排轴编辑卡） */}
          <div className="ax-ff-section-label">
            <strong>这一动</strong>
            {operable && canEdit && <span>可直接改目标、改招或锚定出招前开大</span>}
          </div>
          <div className="ax-ff-action-box">
            <div className="ax-ff-act-top">
              <AvatarMedallion
                name={action.actor}
                element={actorChar?.element}
                size={26}
                square={action.is_enemy || action.is_aha}
                ultReady={action.is_ult}
              />
              <strong style={{ fontSize: 13.5 }}>{displayName}</strong>
              <span className="ax-ff-type-tag">{skillTypeLabel}</span>
              <span className="ax-ff-skill-name">{action.skill_name}</span>
            </div>

            <div className="ax-ff-target-row">
              <div className="ax-ff-target-main">
                <span className="ax-ff-muted">目标</span>
                {targetInfo.isAllyTarget && targetInfo.primaryTarget ? (
                  <span className="ax-ff-target-unit">
                    <AvatarMedallion
                      name={targetInfo.primaryTarget}
                      element={charMap[targetInfo.primaryTarget]?.element}
                      size={22}
                    />
                    <strong>{targetInfo.primaryTarget}</strong>
                  </span>
                ) : targetInfo.scope === 'blast' ? (
                  <div style={{ display: 'flex', flexDirection: 'column', gap: 1 }}>
                    <strong>扩散 · {targetInfo.primaryTarget || '自动目标'}</strong>
                    {targetInfo.adjacentTargets.length > 0 && (
                      <span className="ax-ff-adj-note">相邻：{targetInfo.adjacentTargets.join(' / ')}</span>
                    )}
                  </div>
                ) : (
                  <strong>{targetInfo.badgeText}</strong>
                )}
              </div>

              {canEdit && operable && targetInfo.editable && (
                <button
                  type="button"
                  className="ax-btn is-sm"
                  disabled={simulating}
                  onClick={() => setPickingTarget((prev) => !prev)}
                >
                  {pickingTarget ? '收起' : '更换目标'}
                </button>
              )}
            </div>

            {pickingTarget && canEdit && operable && targetInfo.editable && (
              <div className="ax-ff-target-picker">
                {targetChoices.map((opt) => {
                  const active = currentTargetOverride === opt.value;
                  return (
                    <button
                      key={opt.value}
                      type="button"
                      disabled={simulating}
                      className={`ax-ff-pill ${active ? 'is-active' : ''}`}
                      onClick={() => handleSwitchTarget(opt.value)}
                    >
                      {opt.isAlly && (
                        <AvatarMedallion name={opt.value} element={charMap[opt.value]?.element} size={18} />
                      )}
                      {opt.label}
                    </button>
                  );
                })}
              </div>
            )}

            {canEdit && operable && turnIdx && (
              <div className="ax-ff-pill-row">
                <button
                  type="button"
                  className="ax-ff-pill"
                  disabled={simulating}
                  onClick={() => handleSwitchTurnSkill(isCurrentActionSkill ? 'basic' : 'skill')}
                >
                  第 {turnIdx} 动改{isCurrentActionSkill ? '普攻' : '战技'}
                </button>

                {teamNames.map((mate) => {
                  const nUlt = nextUltIndexByMember[mate] ?? 1;
                  const mp = getOrCreateMemberPlan(mate);
                  const anchor = mp.ult_delays?.[String(nUlt)];
                  const matched =
                    anchor?.window === 'turn_begin' &&
                    anchor.actor === action.actor &&
                    Number(anchor.action ?? 0) === turnIdx;
                  return (
                    <button
                      key={mate}
                      type="button"
                      disabled={simulating}
                      className={`ax-ff-pill ${matched ? 'is-active' : ''}`}
                      title={
                        matched
                          ? `已锚定 ${mate} 第 ${nUlt} 大在此动前开，点击取消`
                          : `安排 ${mate} 第 ${nUlt} 大于 ${action.actor} 第 ${turnIdx} 动出招前插队施放`
                      }
                      onClick={() => handleTogglePreTurnUlt(mate)}
                    >
                      {mate}·出招前开大
                    </button>
                  );
                })}

                <button
                  type="button"
                  className={`ax-ff-pill ${isLocked ? 'is-locked' : ''}`}
                  disabled={simulating}
                  onClick={handleToggleLock}
                >
                  {isLocked ? <Lock size={11} /> : <Unlock size={11} />}
                  {isLocked ? '已锁此步' : '锁到此步'}
                </button>
              </div>
            )}

            {canEdit && operable && ultIdx && (
              <>
                <div className="ax-ff-pill-row">
                  <button
                    type="button"
                    disabled={simulating}
                    className={`ax-ff-pill ${!currentUltAnchor ? 'is-active' : ''}`}
                    onClick={() => handleSetUltAnchor(null)}
                  >
                    立即插队
                  </button>
                  {hasMultiWave && (
                    <button
                      type="button"
                      disabled={simulating}
                      className={`ax-ff-pill ${
                        currentUltAnchor?.window === 'wave_start' && currentUltAnchor.wave === 2 ? 'is-active' : ''
                      }`}
                      onClick={() => handleSetUltAnchor({ window: 'wave_start', wave: 2 })}
                    >
                      留到第 2 波开
                    </button>
                  )}
                  <button
                    type="button"
                    disabled={simulating}
                    className={`ax-ff-pill ${currentUltAnchor?.hold_never ? 'is-active' : ''}`}
                    onClick={() => handleSetUltAnchor({ hold_never: true })}
                  >
                    憋大保留
                  </button>
                  <button
                    type="button"
                    className={`ax-ff-pill ${isLocked ? 'is-locked' : ''}`}
                    disabled={simulating}
                    onClick={handleToggleLock}
                  >
                    {isLocked ? <Lock size={11} /> : <Unlock size={11} />}
                    {isLocked ? '已锁此大' : '锁到此大'}
                  </button>
                </div>
                <div className="ax-ff-drag-tip">提示：可直接在左侧拖拽此金色终结技卡片，放到任意一动前后调整时机。</div>
              </>
            )}
          </div>

          {/* 4) 可折叠 计算过程 */}
          <div className="ax-ff-calc-wrap">
            <button
              type="button"
              className="ax-ff-calc-toggle"
              onClick={() => setCalcExpanded((v) => !v)}
            >
              {calcExpanded ? <ChevronDown size={13} /> : <ChevronRight size={13} />}
              <span>计算过程</span>
              <span className="ax-ff-calc-cnt">{calcDetailCount} 条</span>
            </button>

            {calcExpanded && (
              <div className="ax-ff-calc-body">
                {dmgByTarget.length > 0 && (
                  <div className="ax-ff-calc-card">
                    <div className="ax-ff-calc-title">伤害拆分（按目标）</div>
                    {dmgByTarget.map(([tgt, val]) => {
                      const pct = action.damage > 0 ? (val / action.damage) * 100 : 0;
                      return (
                        <div key={tgt} className="ax-ff-calc-line">
                          <span>{tgt}</span>
                          <strong>
                            {Math.round(val).toLocaleString()} ({pct.toFixed(1)}%)
                          </strong>
                        </div>
                      );
                    })}
                  </div>
                )}

                {dmgByType.length > 0 && (
                  <div className="ax-ff-calc-card">
                    <div className="ax-ff-calc-title">伤害构成（按类型）</div>
                    {dmgByType.map(([dt, val]) => {
                      const pct = action.damage > 0 ? (val / action.damage) * 100 : 0;
                      return (
                        <div key={dt} className="ax-ff-calc-line">
                          <span>{formatDamageTypeCn(dt)}</span>
                          <strong>
                            {Math.round(val).toLocaleString()} ({pct.toFixed(1)}%)
                          </strong>
                        </div>
                      );
                    })}
                  </div>
                )}

                {(energyChanges.length > 0 || healTotal > 0 || shieldTotal > 0 || ultTimingLabel || currentUltAnchor) && (
                  <div className="ax-ff-calc-card">
                    <div className="ax-ff-calc-title">附带效果与时机</div>
                    {ultTimingLabel && (
                      <div className="ax-ff-calc-line">
                        <span>实际施放时机</span>
                        <strong>{ultTimingLabel}</strong>
                      </div>
                    )}
                    {currentUltAnchor && (
                      <div className="ax-ff-calc-line">
                        <span>排轴延大设置</span>
                        <strong>{formatAnchorDescription(currentUltAnchor)}</strong>
                      </div>
                    )}
                    {energyChanges.map((ec) => (
                      <div key={`calc-${ec.actor}`} className="ax-ff-calc-line">
                        <span>{ec.actor} 能量变动</span>
                        <strong>
                          {ec.before.toFixed(1)} → {ec.after.toFixed(1)} ({ec.delta > 0 ? `+${ec.delta}` : ec.delta})
                        </strong>
                      </div>
                    ))}
                    {healTotal > 0 && (
                      <div className="ax-ff-calc-line">
                        <span>我方累计治疗</span>
                        <strong>+{Math.round(healTotal).toLocaleString()}</strong>
                      </div>
                    )}
                    {shieldTotal > 0 && (
                      <div className="ax-ff-calc-line">
                        <span>我方累计护盾</span>
                        <strong>+{Math.round(shieldTotal).toLocaleString()}</strong>
                      </div>
                    )}
                  </div>
                )}

                {calcDetailCount === 0 && (
                  <div className="ax-ff-calc-card" style={{ color: 'var(--ax-ink-muted)' }}>
                    本动无额外伤害或资源变动明细。
                  </div>
                )}
              </div>
            )}
          </div>
        </div>
      )}

      {tab === 'state' && (
        <div className="ax-bf-panel">
          <div className="ax-bf-header">
            <strong className="ax-bf-title">
              {displayName} {action.av.toFixed(1)} AV 结算完
            </strong>
            <div className="ax-bf-sp-line">
              <span>战技点</span>
              <strong className="ax-bf-sp-num">
                {stateAfter ? (stateAfter.sp !== null ? stateAfter.sp : action.sp_after ?? '—') : action.sp_after ?? '—'}
              </strong>
              {stateAfter?.sp === null && (
                <span className="ax-ff-muted" style={{ fontSize: 11.5 }}>
                  （点「VM 重算」同步精确战技点）
                </span>
              )}
            </div>
          </div>

          {stateAfter ? (
            <>
              {/* 4 列我方状态卡片网格 */}
              <div className="ax-bf-ally-grid">
                {mainAllies.map((ally) => {
                  const isActing = ally.name === action.actor;
                  const isBuffOpen = expandedUnitBuffs === ally.name;
                  const hpPct = ally.max_hp > 0 ? Math.max(0, Math.min(100, (ally.current_hp / ally.max_hp) * 100)) : 0;
                  const shPct = ally.max_hp > 0 ? Math.max(0, Math.min(100, (ally.shield / ally.max_hp) * 100)) : 0;
                  const enPct =
                    ally.max_energy > 0 ? Math.max(0, Math.min(100, (ally.energy / ally.max_energy) * 100)) : 0;

                  return (
                    <button
                      key={ally.name}
                      type="button"
                      className={`ax-bf-ally-card ${isActing ? 'is-acting' : ''} ${
                        isBuffOpen ? 'is-buff-open' : ''
                      } ${!ally.alive ? 'is-down' : ''}`}
                      onClick={() => setExpandedUnitBuffs((prev) => (prev === ally.name ? null : ally.name))}
                      title={`点击查看 ${ally.name} 当前生效状态（${ally.buff_count} 项）`}
                    >
                      <div className="ax-bf-ally-visual">
                        <AvatarMedallion name={ally.name} element={ally.element} size={40} ultReady={ally.max_energy > 0 && ally.energy >= ally.max_energy - 0.2} />
                        <EnergyLiquidOrb energy={ally.energy} maxEnergy={ally.max_energy} element={ally.element} size={42} />
                      </div>

                      <div className="ax-bf-bars">
                        <div className="ax-bf-stat-row">
                          <div className="ax-bf-track">
                            <div className="ax-bf-fill-hp" style={{ width: `${hpPct}%` }} />
                            {shPct > 0 && <div className="ax-bf-fill-shield" style={{ width: `${shPct}%` }} />}
                          </div>
                          <span className="ax-bf-num">
                            {Math.round(ally.current_hp)}
                            {ally.shield > 0 ? `+${Math.round(ally.shield)}` : ''}
                          </span>
                        </div>
                        <div className="ax-bf-stat-row">
                          <div className="ax-bf-track">
                            <div className="ax-bf-fill-en" style={{ width: `${enPct}%` }} />
                          </div>
                          <span className="ax-bf-num">
                            {Math.round(ally.energy)}/{Math.round(ally.max_energy)}
                          </span>
                        </div>
                      </div>

                      <div className="ax-bf-ally-foot">
                        <strong className="ax-bf-ally-name">{ally.name}</strong>
                        {ally.buff_count > 0 && <span className="ax-bf-buff-dot">{ally.buff_count}</span>}
                      </div>
                    </button>
                  );
                })}
              </div>

              {memosprites.length > 0 && (
                <div className="ax-bf-memo-row">
                  {memosprites.map((m) => (
                    <button
                      key={m.name}
                      type="button"
                      className={`ax-ff-pill ${expandedUnitBuffs === m.name ? 'is-active' : ''}`}
                      onClick={() => setExpandedUnitBuffs((prev) => (prev === m.name ? null : m.name))}
                    >
                      <span>忆灵 · {m.name}</span>
                      <span style={{ fontFamily: 'var(--ax-mono)', fontSize: 11 }}>
                        HP {Math.round(m.current_hp)}/{Math.round(m.max_hp)}
                      </span>
                      {m.buff_count > 0 && <span className="ax-bf-buff-dot">{m.buff_count}</span>}
                    </button>
                  ))}
                </div>
              )}

              {/* 点击我方卡片展开该角色可见状态明细 */}
              {selectedAllyForBuffs && (
                <div className="ax-bf-buff-drawer">
                  <div className="ax-bf-buff-drawer-head">
                    <strong>
                      {selectedAllyForBuffs.name} 当前状态 ({selectedAllyForBuffs.buff_count})
                    </strong>
                    <button
                      type="button"
                      className="ax-ff-close-mini"
                      onClick={() => setExpandedUnitBuffs(null)}
                    >
                      收起
                    </button>
                  </div>
                  {selectedAllyForBuffs.buffs.length === 0 ? (
                    <div style={{ fontSize: 12, color: 'var(--ax-ink-muted)' }}>当前无生效 Buff/Debuff。</div>
                  ) : (
                    <div className="ax-bf-buff-tags">
                      {selectedAllyForBuffs.buffs.map((b) => {
                        const tone = b.type === 'Debuff' ? 'is-debuff' : b.type === 'Buff' ? 'is-buff' : 'is-other';
                        return (
                          <span key={`${b.id}-${b.name}`} className={`ax-bf-buff-tag ${tone}`}>
                            {b.name}
                            {b.layer > 1 ? ` ×${b.layer}` : ''}
                            {b.life_time !== null && b.life_time > 0 ? ` · ${b.life_time}T` : ''}
                          </span>
                        );
                      })}
                    </div>
                  )}
                </div>
              )}

              {/* 敌方当前血量 / 韧性 / Debuff */}
              {stateAfter.enemies.length > 0 && (
                <div className="ax-bf-enemy-sec">
                  <div className="ax-bf-subhead">场上敌方状态 ({stateAfter.enemies.length})</div>
                  <div className="ax-bf-enemy-list">
                    {stateAfter.enemies.map((en) => {
                      const hpPct = en.max_hp > 0 ? Math.max(0, Math.min(100, (en.current_hp / en.max_hp) * 100)) : 100;
                      const tPct =
                        en.max_toughness > 0 ? Math.max(0, Math.min(100, (en.current_toughness / en.max_toughness) * 100)) : 0;
                      return (
                        <div key={en.name} className="ax-bf-enemy-row">
                          <div className="ax-bf-enemy-top">
                            <div style={{ display: 'flex', alignItems: 'center', gap: 6 }}>
                              {en.is_boss && <span className="ax-badge is-brand">首领</span>}
                              <strong style={{ fontSize: 12.5 }}>{en.name}</strong>
                              {en.is_broken && <span className="ax-badge is-warn">已击破</span>}
                            </div>
                            <span style={{ fontFamily: 'var(--ax-mono)', fontSize: 11.5, color: 'var(--ax-ink-soft)' }}>
                              {en.max_hp > 0
                                ? `${Math.round(en.current_hp).toLocaleString()} / ${Math.round(en.max_hp).toLocaleString()} (${hpPct.toFixed(0)}%)`
                                : '无限血量'}
                            </span>
                          </div>
                          <div className="ax-bf-enemy-bars">
                            <div className="ax-bf-track">
                              <div className="ax-bf-fill-enemy-hp" style={{ width: `${hpPct}%` }} />
                            </div>
                            {en.max_toughness > 0 && (
                              <div className="ax-bf-track" title={`韧性 ${Math.round(en.current_toughness)}/${Math.round(en.max_toughness)}`}>
                                <div className="ax-bf-fill-tough" style={{ width: `${tPct}%` }} />
                              </div>
                            )}
                          </div>
                          {en.buffs.length > 0 && (
                            <div className="ax-bf-buff-tags" style={{ marginTop: 4 }}>
                              {en.buffs.slice(0, 6).map((b) => (
                                <span
                                  key={`${en.name}-${b.id}-${b.name}`}
                                  className={`ax-bf-buff-tag ${b.type === 'Debuff' ? 'is-debuff' : 'is-other'}`}
                                >
                                  {b.name}
                                  {b.layer > 1 ? ` ×${b.layer}` : ''}
                                  {b.life_time !== null && b.life_time > 0 ? ` · ${b.life_time}T` : ''}
                                </span>
                              ))}
                              {en.buffs.length > 6 && (
                                <span className="ax-ff-muted" style={{ fontSize: 11 }}>
                                  +{en.buffs.length - 6}
                                </span>
                              )}
                            </div>
                          )}
                        </div>
                      );
                    })}
                  </div>
                </div>
              )}
            </>
          ) : (
            <div className="ax-bf-empty-state">
              <span>当前节点暂无每步战场快照。</span>
              {backendOk && hasPreBattleTeam && onRecalculateVm && (
                <button
                  type="button"
                  className="ax-btn is-sm is-primary"
                  disabled={simulating}
                  onClick={onRecalculateVm}
                >
                  {simulating ? '计算中...' : 'VM 重算以生成精确战场状态'}
                </button>
              )}
            </div>
          )}

          {/* 底部轻量队伍输出占比 */}
          {ownerEntries.length > 0 && (
            <div className="ax-bf-dmg-sec">
              <div className="ax-bf-subhead">全队输出占比（含忆灵归属宿主）</div>
              <div style={{ display: 'grid', gap: 7 }}>
                {ownerEntries.map(([name, dmg]) => {
                  const pct = (dmg / ownerTotal) * 100;
                  return (
                    <div key={name} className="ax-bar-row">
                      <div className="ax-bar-head">
                        <span>{name}</span>
                        <strong>
                          {Math.round(dmg).toLocaleString()} ({pct.toFixed(1)}%)
                        </strong>
                      </div>
                      <div className="ax-bar-track">
                        <div className="ax-bar-fill" style={{ width: `${Math.min(100, pct)}%` }} />
                      </div>
                    </div>
                  );
                })}
              </div>
              {Object.keys(damageByType).length > 0 && (
                <div style={{ display: 'flex', flexWrap: 'wrap', gap: 6, marginTop: 6 }}>
                  {Object.entries(damageByType).map(([k, v]) => (
                    <span key={k} className="ax-badge">
                      {formatDamageTypeCn(k)}: {((v / ownerTotal) * 100).toFixed(1)}%
                    </span>
                  ))}
                </div>
              )}
            </div>
          )}
        </div>
      )}
    </aside>
  );
};
