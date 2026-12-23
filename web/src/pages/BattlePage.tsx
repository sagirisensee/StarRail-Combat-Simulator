import React, { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';
import { Bot, Crosshair, FastForward, RotateCcw, Save, Shield, Swords, Undo2, X, Zap } from 'lucide-react';
import { AvatarMedallion } from '../components/AvatarMedallion';
import { resolveSkillType, shouldShowSkillTypeBadge } from '../lib/dict';
import { useWorkspace } from '../state/workspace';
import type { ActionBarToken, ManualTimelineEvent, StageAllyUnit, StageEnemyUnit, StageModifierInfo } from '../types';

const ELEMENT_CN_MAP: Record<string, string> = {
  Physical: '物理',
  Fire: '火',
  Ice: '冰',
  Lightning: '雷',
  Thunder: '雷',
  Wind: '风',
  Quantum: '量子',
  Imaginary: '虚数',
};

const ELEMENT_COLOR_MAP: Record<string, string> = {
  Physical: '#e5e7eb',
  Fire: '#ff7a59',
  Ice: '#7dd3fc',
  Lightning: '#c084fc',
  Thunder: '#c084fc',
  Wind: '#4ade80',
  Quantum: '#818cf8',
  Imaginary: '#facc15',
};

interface ActiveVfxBeam {
  key: string;
  x1: number;
  y1: number;
  x2: number;
  y2: number;
  color: string;
}

interface ActiveDmgPopup {
  key: string;
  x: number;
  y: number;
  damage: number;
  isCrit: boolean;
  isEnemyHit: boolean;
  toughnessDamage: number;
}

interface ActiveVfxFrame {
  event: ManualTimelineEvent;
  beams: ActiveVfxBeam[];
  popups: ActiveDmgPopup[];
  hitTargets: Set<string>;
}

function formatElementCn(el: string): string {
  return ELEMENT_CN_MAP[el] ?? el;
}

function isElationToken(tok: ActionBarToken): boolean {
  return Boolean(tok.is_elation_event) || /elation|aha|阿哈/i.test(tok.name);
}

function formatActionBarName(tok: ActionBarToken): string {
  if (isElationToken(tok)) return '星神★阿哈';
  if (tok.display_name && tok.display_name.trim().length > 0) return tok.display_name.trim();
  if (tok.name.startsWith('BattleEvent_')) {
    const cleaned = tok.name
      .replace(/^BattleEvent_(Avatar_|Monster_)?/, '')
      .replace(/_\d+$/, '')
      .replace(/_/g, ' ');
    return cleaned.trim() || '倒计时';
  }
  return tok.name;
}

function formatShortModName(raw: string): string {
  if (/[\u4e00-\u9fa5]/.test(raw)) return raw;
  const stripped = raw
    .replace(/^M?(?:Avatar|Servant|Monster|BattleEvent)_[^_]+_(?:\d+_)?/, '')
    .replace(/^Modifier_/, '')
    .replace(/^M_/, '')
    .replace(/_/g, ' ')
    .trim();
  const base = stripped || raw;
  return base.length > 10 ? `${base.slice(0, 10)}…` : base;
}

function formatStatusTypeLabel(t?: string | null): { label: string; cls: string } {
  if (t === 'Buff') return { label: '增益', cls: 'is-buff' };
  if (t === 'Debuff') return { label: '负面', cls: 'is-debuff' };
  return { label: '状态', cls: 'is-other' };
}

function cleanStatusDesc(desc?: string | null): string {
  if (!desc) return '';
  return desc.replace(/#\d+\[[a-zA-Z0-9]+\]%?/g, '…').trim();
}

function pickKeyStackMods(mods: StageModifierInfo[], limit = 3): Array<{ key: string; label: string; layer: number; maxLayer: number; isVisible: boolean }> {
  const best = new Map<string, { label: string; layer: number; maxLayer: number; isVisible: boolean }>();
  for (const m of mods) {
    if (m.layer <= 0 || m.max_layer <= 1) continue;
    // 严格按官方 *StatusConfig*.json 可见状态过滤，避免内部计数器（如 Skill03 Ca...）漏到头像下方
    if (!m.is_visible || !m.display_name) continue;
    const label = m.display_name;
    const prev = best.get(label);
    if (!prev || m.layer > prev.layer) {
      best.set(label, { label, layer: m.layer, maxLayer: m.max_layer, isVisible: true });
    }
  }
  return Array.from(best.entries())
    .sort((a, b) => b[1].layer - a[1].layer)
    .slice(0, limit)
    .map(([key, v]) => ({ key, ...v }));
}

function pickKeyFieldDots(
  mods: StageModifierInfo[],
  ownerName: string,
  limit = 2,
): Array<{ key: string; modName: string; label: string; rem: number }> {
  const best = new Map<string, { modName: string; label: string; rem: number }>();
  for (const m of mods) {
    if (!m.is_visible || !m.display_name) continue;
    if (m.caster !== ownerName || m.max_layer > 1) continue;
    if (m.life_time === null || m.life_time <= 0 || m.life_time > 6) continue;
    if (!m.is_aura_host && !m.is_skill_icon) continue;
    const rem = Math.ceil(m.life_time);
    const label = m.display_name;
    const prev = best.get(label);
    if (!prev || rem > prev.rem) {
      best.set(label, { modName: m.name, label, rem });
    }
  }
  return Array.from(best.entries())
    .sort((a, b) => b[1].rem - a[1].rem)
    .slice(0, limit)
    .map(([key, v]) => ({ key, ...v }));
}

interface BuffToast {
  id: string;
  unitName: string;
  label: string;
  isDebuff: boolean;
  delayMs: number;
}

function formatBattleSkillLabel(skillName: string, actionType: string, displayName?: string | null): string {
  if (displayName && displayName.trim().length > 0) {
    return displayName.trim();
  }
  if (!skillName || /^[A-Za-z0-9_]+$/.test(skillName)) {
    const low = `${actionType} ${skillName}`.toLowerCase();
    if (low.includes('elation') || low.includes('skill20') || low.includes('skillaha')) return '欢愉技';
    if (low.includes('skill11')) return '强化普攻';
    if (low.includes('skill21')) return '强化战技';
    if (low.includes('ultimate') || low.includes('skill03') || low.includes('ultra')) return '终结技';
    if (low.includes('servant') || low.includes('memosprite')) return '忆灵技';
    if (low.includes('insert') || low.includes('followup')) return '追加攻击';
    if (low.includes('skill02') || low.includes('bpskill') || low === 'skill ') return '战技';
    if (low.includes('skill01') || low.includes('basic') || low.includes('normal')) return '普攻';
    if (low.includes('enemy')) return '敌方攻击';
    return '技能释放';
  }
  return skillName;
}

export const BattlePage: React.FC = () => {
  const {
    backendOk,
    session,
    manualStepData,
    manualDecisions,
    manualBusy,
    manualUseRng,
    manualSeed,
    setManualRngConfig,
    navigate,
    startManualBattle,
    submitManualDecision,
    undoManualDecision,
    resetManualBattle,
    autoFinishManualBattle,
    applyManualPlanToTimeline,
  } = useWorkspace();

  const [selectedTarget, setSelectedTarget] = useState<string>('');
  const [pendingUltActor, setPendingUltActor] = useState<StageAllyUnit | null>(null);
  const skillHoldActiveRef = useRef<boolean>(false);
  const skillHoldTimerRef = useRef<number | null>(null);
  const skillHoldActorRef = useRef<string | null>(null);
  const [skillHoldTick, setSkillHoldTick] = useState<number>(0);

  const stopSkillHold = useCallback(() => {
    if (skillHoldTimerRef.current !== null) {
      window.clearTimeout(skillHoldTimerRef.current);
      skillHoldTimerRef.current = null;
    }
    skillHoldActiveRef.current = false;
    skillHoldActorRef.current = null;
  }, []);
  const [inspectModsUnit, setInspectModsUnit] = useState<StageAllyUnit | StageEnemyUnit | null>(null);
  const [logOpen, setLogOpen] = useState(true);
  const [playbackSpeed, setPlaybackSpeed] = useState<1 | 2 | 0>(1);
  const [playbackQueue, setPlaybackQueue] = useState<ManualTimelineEvent[]>([]);
  const [activeEvent, setActiveEvent] = useState<ManualTimelineEvent | null>(null);
  const [vfxFrame, setVfxFrame] = useState<ActiveVfxFrame | null>(null);
  const [buffToasts, setBuffToasts] = useState<BuffToast[]>([]);
  const [buffFlashUnits, setBuffFlashUnits] = useState<Record<string, 'buff' | 'debuff'>>({});

  const stageFieldRef = useRef<HTMLDivElement | null>(null);
  const unitRefs = useRef<Map<string, HTMLDivElement>>(new Map());
  const lastSeenSeqRef = useRef<number>(0);
  const maxDotTurnsRef = useRef<Map<string, number>>(new Map());
  const prevVisibleModsRef = useRef<Map<string, Map<string, number>>>(new Map());
  const prevBattleSeqForBuffsRef = useRef<number>(0);
  const buffTimerRef = useRef<number | null>(null);

  const setUnitRef = useCallback((name: string) => (el: HTMLDivElement | null) => {
    if (el) unitRefs.current.set(name, el);
    else unitRefs.current.delete(name);
  }, []);

  useEffect(() => {
    if (backendOk && session && session.pre_battle_team.length > 0 && !manualStepData && !manualBusy) {
      void startManualBattle();
    }
  }, [backendOk, manualBusy, manualStepData, session, startManualBattle]);

  useEffect(() => {
    if (!inspectModsUnit) return;
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === 'Escape') setInspectModsUnit(null);
    };
    window.addEventListener('keydown', onKeyDown);
    return () => window.removeEventListener('keydown', onKeyDown);
  }, [inspectModsUnit]);

  const state = manualStepData?.state ?? null;
  const prompt = state?.prompt ?? null;

  const visibleBattleLog = useMemo(
    () =>
      (state?.timeline ?? []).filter(
        (row) => !row.actor.startsWith('__') && !(row.actor.startsWith('BattleEvent_') && row.damage <= 0),
      ),
    [state?.timeline],
  );

  // 检测新生成的我方/敌方行动事件并推入演出队列
  useEffect(() => {
    if (!state) {
      lastSeenSeqRef.current = 0;
      prevVisibleModsRef.current = new Map();
      prevBattleSeqForBuffsRef.current = 0;
      if (buffTimerRef.current !== null) {
        window.clearTimeout(buffTimerRef.current);
        buffTimerRef.current = null;
      }
      setBuffToasts([]);
      setBuffFlashUnits({});
      setPlaybackQueue([]);
      setActiveEvent(null);
      setVfxFrame(null);
      return;
    }
    const maxSeq = state.timeline.length > 0 ? state.timeline[state.timeline.length - 1].seq : 0;

    // 计算每个单位新增/叠层的游戏内可见状态，用于头像闪烁提示
    const nextModsMap = new Map<string, Map<string, number>>();
    const allUnits: Array<StageAllyUnit | StageEnemyUnit> = [...state.allies, ...state.enemies];
    for (const u of allUnits) {
      const um = new Map<string, number>();
      for (const m of u.modifiers) {
        if (m.is_visible && m.display_name) {
          um.set(m.display_name, Math.max(um.get(m.display_name) ?? 0, m.layer));
        }
      }
      nextModsMap.set(u.name, um);
    }
    if (maxSeq < prevBattleSeqForBuffsRef.current) {
      // 撤销或重开
      prevVisibleModsRef.current = nextModsMap;
      prevBattleSeqForBuffsRef.current = maxSeq;
      if (buffTimerRef.current !== null) {
        window.clearTimeout(buffTimerRef.current);
        buffTimerRef.current = null;
      }
      setBuffToasts([]);
      setBuffFlashUnits({});
    } else if (maxSeq > prevBattleSeqForBuffsRef.current) {
      const hadPrev = prevBattleSeqForBuffsRef.current > 0;
      const prevMods = prevVisibleModsRef.current;
      prevVisibleModsRef.current = nextModsMap;
      prevBattleSeqForBuffsRef.current = maxSeq;
      if (hadPrev && playbackSpeed !== 0) {
        const addedToasts: BuffToast[] = [];
        const flashes: Record<string, 'buff' | 'debuff'> = {};
        for (const u of allUnits) {
          const prevU = prevMods.get(u.name) ?? new Map<string, number>();
          const seenLabel = new Set<string>();
          let unitCount = 0;
          for (const m of u.modifiers) {
            if (!m.is_visible || !m.display_name || seenLabel.has(m.display_name)) continue;
            seenLabel.add(m.display_name);
            const prevLayer = prevU.get(m.display_name);
            const isDebuff = m.status_type === 'Debuff';
            if (prevLayer === undefined || (m.max_layer > 1 && m.layer > prevLayer)) {
              const label =
                prevLayer === undefined ? m.display_name : `${m.display_name} +${m.layer - prevLayer}`;
              if (unitCount < 3) {
                addedToasts.push({
                  id: `${maxSeq}-${u.name}-${m.display_name}-${unitCount}`,
                  unitName: u.name,
                  label,
                  isDebuff,
                  delayMs: unitCount * 120,
                });
              }
              unitCount += 1;
              if (!flashes[u.name] || isDebuff) {
                flashes[u.name] = isDebuff ? 'debuff' : 'buff';
              }
            }
          }
        }
        if (addedToasts.length > 0) {
          setBuffToasts(addedToasts);
          setBuffFlashUnits(flashes);
          if (buffTimerRef.current !== null) window.clearTimeout(buffTimerRef.current);
          buffTimerRef.current = window.setTimeout(() => {
            setBuffToasts([]);
            setBuffFlashUnits({});
            buffTimerRef.current = null;
          }, 1250);
        }
      }
    }
    if (maxSeq < lastSeenSeqRef.current) {
      // 撤销或重开：立刻清空旧演出队列
      lastSeenSeqRef.current = maxSeq;
      if (maxSeq === 0) maxDotTurnsRef.current.clear();
      setPlaybackQueue([]);
      setActiveEvent(null);
      setVfxFrame(null);
      return;
    }
    if (maxSeq > lastSeenSeqRef.current) {
      const prev = lastSeenSeqRef.current;
      lastSeenSeqRef.current = maxSeq;
      if (playbackSpeed === 0) {
        return;
      }
      const added = visibleBattleLog.filter((row) => row.seq > prev);
      if (added.length > 0) {
        // 避免托管跳过几十回合时排队过久，只保留最近 8 条做动画
        const slice = added.length > 8 ? added.slice(-8) : added;
        setPlaybackQueue((q) => [...q, ...slice]);
      }
    }
  }, [playbackSpeed, state, visibleBattleLog]);

  // 逐帧驱动播放队列
  useEffect(() => {
    if (playbackSpeed === 0) {
      if (playbackQueue.length > 0) setPlaybackQueue([]);
      if (activeEvent) setActiveEvent(null);
      if (vfxFrame) setVfxFrame(null);
      return;
    }
    if (activeEvent) {
      const dur = playbackSpeed === 2 ? 290 : 580;
      const timer = window.setTimeout(() => {
        setActiveEvent(null);
        setVfxFrame(null);
      }, dur);
      return () => window.clearTimeout(timer);
    }
    if (playbackQueue.length > 0) {
      const [next, ...rest] = playbackQueue;
      setPlaybackQueue(rest);
      setActiveEvent(next);
    }
  }, [activeEvent, playbackQueue, playbackSpeed, vfxFrame]);

  // 根据 DOM 坐标生成攻击射线、命中闪烁与飘字
  useLayoutEffect(() => {
    if (!activeEvent || !stageFieldRef.current) {
      setVfxFrame(null);
      return;
    }
    const containerRect = stageFieldRef.current.getBoundingClientRect();
    if (containerRect.width <= 0 || containerRect.height <= 0) {
      setVfxFrame(null);
      return;
    }

    const getCenter = (name: string): { x: number; y: number } | null => {
      const el = unitRefs.current.get(name);
      if (!el) return null;
      const r = el.getBoundingClientRect();
      return {
        x: r.left - containerRect.left + r.width / 2,
        y: r.top - containerRect.top + r.height / 2,
      };
    };

    const isEnemyAtk = activeEvent.is_enemy;
    const fromPt =
      getCenter(activeEvent.actor) ?? {
        x: containerRect.width / 2,
        y: isEnemyAtk ? containerRect.height * 0.18 : containerRect.height * 0.82,
      };

    const fallbackTargets =
      activeEvent.hits && activeEvent.hits.length > 0
        ? activeEvent.hits.map((h) => h.target)
        : activeEvent.targets && activeEvent.targets.length > 0
          ? activeEvent.targets
          : [];

    const beamColor = isEnemyAtk
      ? '#ff4769'
      : activeEvent.is_ult
        ? '#f5ca69'
        : ELEMENT_COLOR_MAP[activeEvent.hits?.[0]?.element ?? ''] ?? '#5be3c6';

    const hitTargets = new Set<string>();
    const beams: ActiveVfxBeam[] = [];
    const popups: ActiveDmgPopup[] = [];

    if (activeEvent.hits && activeEvent.hits.length > 0) {
      activeEvent.hits.forEach((hit, idx) => {
        hitTargets.add(hit.target);
        const toPt =
          getCenter(hit.target) ?? {
            x: containerRect.width / 2 + (idx - (activeEvent.hits!.length - 1) / 2) * 80,
            y: isEnemyAtk ? containerRect.height * 0.78 : containerRect.height * 0.22,
          };
        beams.push({
          key: `${activeEvent.seq}-b-${hit.target}-${idx}`,
          x1: fromPt.x,
          y1: fromPt.y,
          x2: toPt.x,
          y2: toPt.y,
          color: beamColor,
        });
        popups.push({
          key: `${activeEvent.seq}-p-${hit.target}-${idx}`,
          x: toPt.x,
          y: toPt.y - 16,
          damage: hit.damage,
          isCrit: hit.is_crit,
          isEnemyHit: isEnemyAtk,
          toughnessDamage: hit.toughness_damage,
        });
      });
    } else if (fallbackTargets.length > 0) {
      fallbackTargets.forEach((tgt, idx) => {
        hitTargets.add(tgt);
        const toPt =
          getCenter(tgt) ?? {
            x: containerRect.width / 2 + (idx - (fallbackTargets.length - 1) / 2) * 80,
            y: isEnemyAtk ? containerRect.height * 0.78 : containerRect.height * 0.22,
          };
        beams.push({
          key: `${activeEvent.seq}-b-${tgt}-${idx}`,
          x1: fromPt.x,
          y1: fromPt.y,
          x2: toPt.x,
          y2: toPt.y,
          color: beamColor,
        });
        if (activeEvent.damage > 0 && idx === 0) {
          popups.push({
            key: `${activeEvent.seq}-p-${tgt}-${idx}`,
            x: toPt.x,
            y: toPt.y - 16,
            damage: activeEvent.damage,
            isCrit: false,
            isEnemyHit: isEnemyAtk,
            toughnessDamage: 0,
          });
        }
      });
    } else if (activeEvent.damage > 0 || isEnemyAtk) {
      const toPt = {
        x: containerRect.width / 2,
        y: isEnemyAtk ? containerRect.height * 0.78 : containerRect.height * 0.22,
      };
      beams.push({
        key: `${activeEvent.seq}-b-center`,
        x1: fromPt.x,
        y1: fromPt.y,
        x2: toPt.x,
        y2: toPt.y,
        color: beamColor,
      });
      if (activeEvent.damage > 0) {
        popups.push({
          key: `${activeEvent.seq}-p-center`,
          x: toPt.x,
          y: toPt.y - 16,
          damage: activeEvent.damage,
          isCrit: false,
          isEnemyHit: isEnemyAtk,
          toughnessDamage: 0,
        });
      }
    }

    setVfxFrame({ event: activeEvent, beams, popups, hitTargets });
  }, [activeEvent]);

  const skipPlayback = useCallback(() => {
    setPlaybackQueue([]);
    setActiveEvent(null);
    setVfxFrame(null);
  }, []);

  useEffect(() => {
    setPendingUltActor(null);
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
    prompt?.kind === 'turn_action' || prompt?.kind === 'insert_action' || prompt?.kind === 'auto_turn'
      ? prompt.actor
      : state?.active_actor ?? '';

  const canFireAllyUltNow =
    manualStepData?.status !== 'finished' &&
    (prompt?.kind === 'turn_action' ||
      prompt?.kind === 'insert_action' ||
      prompt?.kind === 'auto_turn' ||
      prompt?.kind === 'ultimate_window');

  const allTargetsForUnit = useMemo(() => {
    if (!prompt) return [];
    if (prompt.kind === 'turn_action' || prompt.kind === 'insert_action') {
      if (prompt.skill_locked) return prompt.basic_targets;
      return Array.from(new Set([...prompt.skill_targets, ...prompt.basic_targets]));
    }
    return [];
  }, [prompt]);

  const visibleAllies = useMemo(
    () => (state?.allies ?? []).filter((al) => !(al.is_memosprite && !al.alive)),
    [state?.allies],
  );

  const primaryAllies = useMemo(
    () => visibleAllies.filter((al) => !al.is_memosprite),
    [visibleAllies],
  );

  const pendingUltTargets = useMemo(
    () => pendingUltActor?.ult_candidates ?? [],
    [pendingUltActor],
  );

  const submitAllyUltCast = useCallback(
    (actor: string, target: string | null) => {
      skipPlayback();
      if (prompt?.kind === 'ultimate_window') {
        void submitManualDecision({ kind: 'ult', casts: [{ actor, target }] });
      } else {
        void submitManualDecision({
          kind: 'ult_now',
          actor,
          before_actor: currentActorName || undefined,
          target,
        });
      }
    },
    [currentActorName, prompt?.kind, skipPlayback, submitManualDecision],
  );

  const handleTriggerAllyUlt = useCallback(
    (al: StageAllyUnit) => {
      if (manualBusy || !al.can_ult || !al.alive) return;
      const cands = al.ult_candidates ?? [];
      if (cands.length === 0) {
        setPendingUltActor(null);
        submitAllyUltCast(al.name, null);
      } else {
        setPendingUltActor((cur) => (cur?.name === al.name ? null : al));
      }
    },
    [manualBusy, submitAllyUltCast],
  );

  const handleBasicClick = useCallback(() => {
    if (manualBusy || (prompt?.kind !== 'turn_action' && prompt?.kind !== 'insert_action')) return;
    skipPlayback();
    const basicTarget =
      prompt.basic_targets.length === 0
        ? null
        : prompt.basic_targets.includes(selectedTarget)
          ? selectedTarget
          : prompt.basic_targets[0];
    void submitManualDecision({
      kind: prompt.kind === 'insert_action' ? 'insert' : 'turn',
      actor: prompt.actor,
      action: 'basic',
      target: basicTarget,
    });
  }, [manualBusy, prompt, selectedTarget, skipPlayback, submitManualDecision]);

  const handleSkillClick = useCallback(() => {
    if (
      manualBusy ||
      (prompt?.kind !== 'turn_action' && prompt?.kind !== 'insert_action') ||
      !prompt.can_skill
    ) {
      return;
    }
    skipPlayback();
    const skillTarget =
      prompt.skill_targets.length === 0
        ? null
        : prompt.skill_targets.includes(selectedTarget)
          ? selectedTarget
          : prompt.skill_targets[0];
    void submitManualDecision({
      kind: prompt.kind === 'insert_action' ? 'insert' : 'turn',
      actor: prompt.actor,
      action: 'skill',
      target: skillTarget,
    });
  }, [manualBusy, prompt, selectedTarget, skipPlayback, submitManualDecision]);

  const startSkillHold = useCallback(
    (actor: string) => {
      stopSkillHold();
      skillHoldActorRef.current = actor;
      handleSkillClick();
      skillHoldTimerRef.current = window.setTimeout(() => {
        skillHoldTimerRef.current = null;
        if (skillHoldActorRef.current === actor) {
          skillHoldActiveRef.current = true;
          setSkillHoldTick((v) => v + 1);
        }
      }, 320);
    },
    [handleSkillClick, stopSkillHold],
  );

  // 长按战技连抽：每次响应回来后若仍按住且处于连动 hold 状态，间隔 160ms 自动续抽
  useEffect(() => {
    if (!skillHoldActiveRef.current) return;
    if (
      !prompt ||
      (prompt.kind !== 'turn_action' && prompt.kind !== 'insert_action') ||
      prompt.actor !== skillHoldActorRef.current ||
      !prompt.in_continuous_hold ||
      !prompt.can_skill
    ) {
      stopSkillHold();
      return;
    }
    if (manualBusy) return;
    const t = window.setTimeout(() => {
      if (skillHoldActiveRef.current && skillHoldActorRef.current === prompt.actor) {
        handleSkillClick();
      }
    }, 160);
    return () => window.clearTimeout(t);
  }, [handleSkillClick, manualBusy, prompt, skillHoldTick, stopSkillHold]);

  useEffect(() => {
    const onGlobalRelease = () => stopSkillHold();
    window.addEventListener('pointerup', onGlobalRelease);
    window.addEventListener('blur', onGlobalRelease);
    return () => {
      window.removeEventListener('pointerup', onGlobalRelease);
      window.removeEventListener('blur', onGlobalRelease);
      stopSkillHold();
    };
  }, [stopSkillHold]);

  // 键盘快捷键：Q 普攻 / E 战技 / 1-4 大招 / A/D 切目标 / Space 跳过演出或继续
  useEffect(() => {
    const onKeyDown = (e: KeyboardEvent) => {
      if (inspectModsUnit) return;
      const target = e.target as HTMLElement | null;
      const tag = target?.tagName?.toLowerCase();
      if (tag === 'input' || tag === 'textarea' || tag === 'select' || target?.isContentEditable) {
        return;
      }
      if (e.metaKey || e.ctrlKey || e.altKey) return;

      const k = e.key.toLowerCase();
      if (e.key === 'Escape' && pendingUltActor) {
        e.preventDefault();
        setPendingUltActor(null);
        return;
      }
      if (k === 'q' && (prompt?.kind === 'turn_action' || prompt?.kind === 'insert_action')) {
        e.preventDefault();
        handleBasicClick();
      } else if (
        k === 'e' &&
        (prompt?.kind === 'turn_action' || prompt?.kind === 'insert_action') &&
        prompt.can_skill
      ) {
        e.preventDefault();
        if (!e.repeat) {
          startSkillHold(prompt.actor);
        }
      } else if ((k === 'a' || k === 'd') && allTargetsForUnit.length > 1) {
        e.preventDefault();
        const curIdx = allTargetsForUnit.indexOf(selectedTarget);
        const dir = k === 'a' ? -1 : 1;
        const nextIdx = (curIdx + dir + allTargetsForUnit.length) % allTargetsForUnit.length;
        setSelectedTarget(allTargetsForUnit[nextIdx]);
      } else if (k === '1' || k === '2' || k === '3' || k === '4') {
        const slotIdx = Number(k) - 1;
        const al = primaryAllies[slotIdx];
        if (al && al.can_ult && al.alive && canFireAllyUltNow) {
          e.preventDefault();
          handleTriggerAllyUlt(al);
        }
      } else if (e.code === 'Space') {
        if (activeEvent || playbackQueue.length > 0) {
          e.preventDefault();
          skipPlayback();
        } else if (prompt?.kind === 'auto_turn' && !manualBusy) {
          e.preventDefault();
          void submitManualDecision({ kind: 'proceed' });
        } else if (prompt?.kind === 'ultimate_window' && !manualBusy) {
          e.preventDefault();
          void submitManualDecision({ kind: 'ult', casts: [] });
        }
      }
    };
    const onKeyUp = (e: KeyboardEvent) => {
      if (e.key.toLowerCase() === 'e') {
        stopSkillHold();
      }
    };
    window.addEventListener('keydown', onKeyDown);
    window.addEventListener('keyup', onKeyUp);
    return () => {
      window.removeEventListener('keydown', onKeyDown);
      window.removeEventListener('keyup', onKeyUp);
    };
  }, [
    activeEvent,
    allTargetsForUnit,
    canFireAllyUltNow,
    handleBasicClick,
    handleTriggerAllyUlt,
    inspectModsUnit,
    manualBusy,
    pendingUltActor,
    playbackQueue.length,
    primaryAllies,
    prompt,
    selectedTarget,
    skipPlayback,
    startSkillHold,
    stopSkillHold,
    submitManualDecision,
  ]);

  if (!session || !session.pre_battle_team.length) {
    return (
      <div className="ax-card" style={{ padding: 36, textAlign: 'center', display: 'grid', gap: 12, justifyItems: 'center' }}>
        <Swords size={36} color="var(--ax-brand)" />
        <h3 style={{ margin: 0 }}>请先导入战斗日志</h3>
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
        <h3 style={{ margin: 0 }}>手动排轴需要连接本地服务</h3>
        <p style={{ margin: 0, color: 'var(--ax-ink-muted)' }}>
          在本地启动服务即可开启逐动手动排轴（支持终结技插队、撤销与保存）：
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
          ./target/release/hsr serve --port 8000
        </pre>
      </div>
    );
  }

  if (!state) {
    return (
      <div className="ax-card" style={{ padding: 36, textAlign: 'center' }}>
        正在初始化手动战斗舞台...
      </div>
    );
  }

  const displayTotalDamage = Math.abs(state.total_damage) < 0.5 ? 0 : Math.round(state.total_damage);
  const visibleActionBar = state.action_bar.filter((tok) => !tok.name.startsWith('__'));
  const showElationHud = Boolean(state.has_elation_team || state.elation_points > 0 || state.in_elation_time);

  const isPlaying = Boolean(activeEvent);
  const playingActor = activeEvent?.actor ?? '';
  const hitTargetSet = vfxFrame?.hitTargets ?? new Set<string>();
  const calloutClass = activeEvent
    ? activeEvent.is_enemy
      ? 'is-playback-enemy'
      : activeEvent.is_ult
        ? 'is-playback-ult'
        : 'is-playback-ally'
    : '';

  return (
    <div style={{ display: 'flex', flexDirection: 'column', gap: 14 }}>
      <section className="ax-stage-arena">
        {/* 顶栏 HUD 与工具 */}
        <header className="ax-stage-head">
          <div className="ax-stage-metrics">
            <span className="ax-stage-chip">第 {state.cycle + 1} 轮 ({state.cycle}T)</span>
            <span className="ax-stage-chip">第 {state.wave} 波</span>
            <span className="ax-stage-chip">AV {state.av.toFixed(2)}</span>
            <span className="ax-stage-chip is-gold">总伤 {displayTotalDamage.toLocaleString()}</span>
            {showElationHud && (
              <span className={`ax-stage-chip is-elation ${state.in_elation_time ? 'is-live' : ''}`}>
                笑点 {Math.round(state.elation_points)} {state.in_elation_time ? '· 阿哈时刻' : ''}
              </span>
            )}
          </div>

          <div style={{ display: 'flex', flexWrap: 'wrap', alignItems: 'center', gap: 8 }}>
            <div className="ax-speed-group" role="group" aria-label="演出倍速">
              <button
                type="button"
                className={`ax-speed-btn ${playbackSpeed === 1 ? 'is-active' : ''}`}
                onClick={() => setPlaybackSpeed(1)}
              >
                1x
              </button>
              <button
                type="button"
                className={`ax-speed-btn ${playbackSpeed === 2 ? 'is-active' : ''}`}
                onClick={() => setPlaybackSpeed(2)}
              >
                2x
              </button>
              <button
                type="button"
                className={`ax-speed-btn ${playbackSpeed === 0 ? 'is-active' : ''}`}
                onClick={() => {
                  setPlaybackSpeed(0);
                  skipPlayback();
                }}
              >
                跳过
              </button>
            </div>

            <div className="ax-speed-group" role="group" aria-label="随机抽签模式">
              <button
                type="button"
                className={`ax-speed-btn ${manualUseRng ? 'is-active' : ''}`}
                disabled={manualBusy}
                title="开启后按游戏真实概率抽签（如火花大奖）；关闭则固定走最大权重+保底"
                onClick={() => {
                  skipPlayback();
                  void setManualRngConfig(!manualUseRng, manualSeed);
                }}
              >
                {manualUseRng ? '🎲 真实概率' : '📌 固定权重'}
              </button>
              {manualUseRng && (
                <button
                  type="button"
                  className="ax-speed-btn"
                  disabled={manualBusy}
                  title={`当前随机种子 #${manualSeed}，点击切换新种子`}
                  onClick={() => {
                    const nextSeed = Math.floor(Math.random() * 999999) + 1;
                    skipPlayback();
                    void setManualRngConfig(true, nextSeed);
                  }}
                >
                  #{manualSeed} 换种子
                </button>
              )}
            </div>

            {isPlaying && (
              <button type="button" className="ax-stage-btn" style={{ height: 30, fontSize: 12 }} onClick={skipPlayback}>
                <FastForward size={13} /> 立即结算
              </button>
            )}

            <button
              type="button"
              className="ax-stage-btn"
              style={{ height: 32, fontSize: 12.5 }}
              disabled={manualBusy || manualDecisions.length === 0}
              onClick={() => {
                skipPlayback();
                void undoManualDecision();
              }}
            >
              <Undo2 size={13} /> 撤销 ({manualDecisions.length})
            </button>
            <button
              type="button"
              className="ax-stage-btn"
              style={{ height: 32, fontSize: 12.5 }}
              disabled={manualBusy}
              onClick={() => {
                skipPlayback();
                void resetManualBattle();
              }}
            >
              <RotateCcw size={13} /> 重开
            </button>
            {manualStepData?.status !== 'finished' && (
              <button
                type="button"
                className="ax-stage-btn"
                style={{ height: 32, fontSize: 12.5 }}
                disabled={manualBusy}
                onClick={() => {
                  skipPlayback();
                  void autoFinishManualBattle();
                }}
              >
                <Bot size={13} /> 托管余下回合
              </button>
            )}
            <button
              type="button"
              className="ax-stage-btn is-ult"
              style={{ height: 32, fontSize: 12.5 }}
              disabled={manualBusy}
              onClick={() => void applyManualPlanToTimeline()}
            >
              <Save size={13} /> 保存方案回行动轴
            </button>
          </div>
        </header>

        {/* 左侧实时行动轴 + 中央主战场 */}
        <div className="ax-stage-body">
          <aside className="ax-action-bar">
            <h4>
              <span>行动序列</span>
              <span style={{ fontFamily: 'var(--ax-mono)', fontSize: 10.5 }}>AV</span>
            </h4>
            {visibleActionBar.map((tok, i) => {
              const isAnim = Boolean(playingActor) && tok.name === playingActor;
              const isElation = isElationToken(tok);
              const isCountdown = tok.is_countdown && !isElation && !tok.is_enemy;
              const label = formatActionBarName(tok);
              return (
                <div
                  key={`${tok.name}-${i}`}
                  className={`ax-bar-token ${tok.is_active ? 'is-active' : ''} ${tok.is_enemy ? 'is-enemy' : ''} ${
                    tok.is_memosprite ? 'is-memo' : ''
                  } ${isElation ? `is-elation ${state.in_elation_time ? 'is-live' : ''}` : ''} ${
                    isCountdown ? 'is-countdown' : ''
                  } ${isAnim ? 'is-animating' : ''}`}
                >
                  <span className="ax-bar-av">
                    {isAnim ? '行动' : tok.is_active ? '当前' : tok.remaining_av.toFixed(1)}
                  </span>
                  <AvatarMedallion
                    name={label}
                    element={isElation ? 'Imaginary' : tok.element}
                    size={24}
                    square={tok.is_enemy || tok.is_countdown}
                  />
                  <span style={{ overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap', fontWeight: 600 }}>
                    {label}
                  </span>
                  {isElation && (
                    <span className="ax-bar-badge" title="当前队伍笑点数">
                      笑点 {Math.round(state.elation_points)}
                    </span>
                  )}
                </div>
              );
            })}
          </aside>

          <div className="ax-stage-field" ref={stageFieldRef}>
            {/* 轻量级攻击射线 + 爆炸环 + 伤害飘字层 */}
            {vfxFrame && (
              <div className="ax-vfx-layer" aria-hidden="true">
                <svg
                  width="100%"
                  height="100%"
                  style={{ position: 'absolute', inset: 0, overflow: 'visible' }}
                >
                  {vfxFrame.beams.map((b) => (
                    <g key={b.key} style={{ color: b.color }}>
                      <line
                        x1={b.x1}
                        y1={b.y1}
                        x2={b.x2}
                        y2={b.y2}
                        stroke={b.color}
                        strokeWidth={vfxFrame.event.is_ult ? 7 : 4.5}
                        className="ax-vfx-beam"
                      />
                      <line
                        x1={b.x1}
                        y1={b.y1}
                        x2={b.x2}
                        y2={b.y2}
                        strokeWidth={2}
                        className="ax-vfx-beam-core"
                      />
                      <circle cx={b.x2} cy={b.y2} r={16} stroke={b.color} className="ax-vfx-ring" />
                      <g transform={`translate(${b.x2}, ${b.y2})`} className="ax-vfx-burst">
                        <line x1={-16} y1={-16} x2={16} y2={16} stroke={b.color} strokeWidth={2.6} />
                        <line x1={16} y1={-16} x2={-16} y2={16} stroke={b.color} strokeWidth={2.6} />
                        <line x1={0} y1={-22} x2={0} y2={22} stroke="#fff" strokeWidth={1.8} opacity={0.85} />
                        <line x1={-22} y1={0} x2={22} y2={0} stroke="#fff" strokeWidth={1.8} opacity={0.85} />
                      </g>
                    </g>
                  ))}
                </svg>

                {vfxFrame.popups.map((p) => (
                  <div
                    key={p.key}
                    className={`ax-dmg-popup ${
                      p.damage <= 0 ? 'is-zero' : p.isEnemyHit ? 'is-enemy-hit' : 'is-ally-hit'
                    } ${p.isCrit && !p.isEnemyHit ? 'is-crit' : ''}`}
                    style={{ left: p.x, top: p.y }}
                  >
                    {p.isCrit && !p.isEnemyHit && p.damage > 0 && <span className="ax-dmg-tag">暴击</span>}
                    {p.isEnemyHit && p.damage > 0 && <span className="ax-dmg-tag is-enemy">受击</span>}
                    <span>
                      {p.damage > 0 ? `-${Math.round(p.damage).toLocaleString()}` : p.isEnemyHit ? '护盾抵挡' : '命中'}
                    </span>
                  </div>
                ))}
              </div>
            )}

            {/* 敌方阵地 */}
            <div className="ax-enemy-row">
              {state.enemies.map((en) => {
                const hpPct = Math.max(0, Math.min(100, (en.current_hp / en.max_hp) * 100));
                const toughPct =
                  en.max_toughness > 0 ? Math.max(0, Math.min(100, (en.current_toughness / en.max_toughness) * 100)) : 0;
                const isUltCand = Boolean(pendingUltActor && pendingUltTargets.includes(en.name));
                const targeted = pendingUltActor ? false : selectedTarget === en.name;
                const isAtk = Boolean(activeEvent?.is_enemy && playingActor === en.name);
                const isHit = hitTargetSet.has(en.name);
                const enFlash = buffFlashUnits[en.name];
                const enToasts = buffToasts.filter((t) => t.unitName === en.name);
                return (
                  <div
                    key={en.name}
                    ref={setUnitRef(en.name)}
                    data-unit-name={en.name}
                    className={`ax-enemy-unit ${targeted ? 'is-targeted' : ''} ${
                      isUltCand ? 'is-ult-target-cand' : ''
                    } ${isAtk ? 'is-attacking-ally' : ''} ${
                      isHit ? 'is-hit' : ''
                    } ${enFlash ? (enFlash === 'debuff' ? 'is-debuff-flash' : 'is-buff-flash') : ''}`}
                    onClick={() => {
                      if (pendingUltActor && isUltCand && !manualBusy) {
                        const actor = pendingUltActor.name;
                        setPendingUltActor(null);
                        submitAllyUltCast(actor, en.name);
                        return;
                      }
                      if (allTargetsForUnit.includes(en.name)) setSelectedTarget(en.name);
                    }}
                    role="button"
                    tabIndex={0}
                  >
                    {enToasts.length > 0 && (
                      <div className="ax-buff-toast-stack" aria-hidden="true">
                        {enToasts.map((t) => (
                          <span
                            key={t.id}
                            className={`ax-buff-toast ${t.isDebuff ? 'is-debuff' : 'is-buff'}`}
                            style={{ animationDelay: `${t.delayMs}ms` }}
                          >
                            {t.isDebuff ? '▼' : '▲'} {t.label}
                          </span>
                        ))}
                      </div>
                    )}
                    <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center', gap: 6 }}>
                      <strong style={{ fontSize: 13.5, display: 'inline-flex', alignItems: 'center', gap: 5 }}>
                        <span>
                          {en.name} {en.is_boss ? '★' : ''}
                        </span>
                        {targeted && (
                          <span className="ax-target-reticle">
                            <Crosshair size={10} /> 目标
                          </span>
                        )}
                      </strong>
                      <button
                        type="button"
                        className="ax-stage-btn"
                        style={{ height: 22, padding: '0 8px', fontSize: 11 }}
                        title={`共 ${en.modifiers.length} 项（含内部状态）`}
                        onClick={(e) => {
                          e.stopPropagation();
                          setInspectModsUnit(en);
                        }}
                      >
                        状态 {en.modifiers.filter((m) => m.is_visible && m.display_name).length}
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
                          <span style={{ color: en.is_broken ? 'var(--st-enemy)' : undefined }}>
                            {en.is_broken ? '已破韧' : '韧性'}
                          </span>
                          <span>
                            {Math.round(en.current_toughness)} / {Math.round(en.max_toughness)}
                          </span>
                        </div>
                        <div className="ax-meter-track">
                          <div className="ax-meter-fill is-tough" style={{ width: `${toughPct}%` }} />
                        </div>
                      </>
                    )}

                    {en.exo_toughness_active && (en.max_exo_toughness ?? 0) > 0 && (
                      <>
                        <div style={{ fontSize: 10.5, color: '#f5b8da', display: 'flex', justifyContent: 'space-between' }}>
                          <span>虚韧性</span>
                          <span>
                            {Math.round(en.current_exo_toughness ?? 0)} / {Math.round(en.max_exo_toughness!)}
                          </span>
                        </div>
                        <div className="ax-meter-track">
                          <div
                            className="ax-meter-fill is-exo-tough"
                            style={{
                              width: `${Math.max(
                                0,
                                Math.min(100, ((en.current_exo_toughness ?? 0) / en.max_exo_toughness!) * 100),
                              )}%`,
                            }}
                          />
                        </div>
                      </>
                    )}

                    {en.weaknesses.length > 0 && (
                      <div className="ax-weak-row">
                        <span style={{ fontSize: 10.5, color: 'var(--st-muted)' }}>弱点</span>
                        {en.weaknesses.map((w) => (
                          <span
                            key={w}
                            className="ax-weak-chip"
                            style={{ color: ELEMENT_COLOR_MAP[w] ?? undefined }}
                          >
                            {formatElementCn(w)}
                          </span>
                        ))}
                      </div>
                    )}

                    {(() => {
                      const stacks = pickKeyStackMods(en.modifiers, 3);
                      if (stacks.length === 0) return null;
                      return (
                        <div className="ax-stack-row">
                          {stacks.map((s) => (
                            <span
                              key={s.key}
                              className="ax-stack-pill is-enemy"
                              title={`${s.label} ${s.layer}/${s.maxLayer}（点击查看全部 Buff）`}
                              onClick={(e) => {
                                e.stopPropagation();
                                setInspectModsUnit(en);
                              }}
                            >
                              <span>{s.label}</span>
                              <span className="ax-stack-pill-cnt">×{s.layer}</span>
                            </span>
                          ))}
                        </div>
                      );
                    })()}
                  </div>
                );
              })}
            </div>

            {/* 中央招式 / 怪物攻击 / 回合播报横幅 */}
            <div className={`ax-turn-callout ${calloutClass}`}>
              {activeEvent ? (
                <>
                  <strong
                    style={{
                      color: activeEvent.is_enemy
                        ? 'var(--st-enemy)'
                        : activeEvent.is_ult
                          ? 'var(--st-ult)'
                          : 'var(--st-ally)',
                    }}
                  >
                    {activeEvent.is_enemy ? '敌方行动' : activeEvent.is_ult ? '终结技' : '我方行动'} · {activeEvent.actor}{' '}
                    施放 {formatBattleSkillLabel(activeEvent.skill_name, activeEvent.action_type, activeEvent.skill_display_name)}
                  </strong>
                  <span>
                    AV {activeEvent.av.toFixed(2)}
                    {activeEvent.targets && activeEvent.targets.length > 0
                      ? ` · 目标：${activeEvent.targets.join(' / ')}`
                      : ''}
                    {activeEvent.damage > 0
                      ? ` · 造成 ${Math.round(activeEvent.damage).toLocaleString()} 伤害`
                      : ''}
                    {playbackQueue.length > 0 ? `（队列剩余 ${playbackQueue.length}）` : ''}
                  </span>
                </>
              ) : manualStepData?.status === 'finished' ? (
                <>
                  <strong style={{ color: state.cleared ? 'var(--st-ally)' : 'var(--st-enemy)' }}>
                    {state.cleared ? '战斗通关！' : state.team_wiped ? '我方团灭' : '已达到预算上限'}
                  </strong>
                  <span>
                    {state.cycle}T · {state.av.toFixed(2)} AV · 总伤害 {Math.round(state.total_damage).toLocaleString()}
                  </span>
                </>
              ) : pendingUltActor ? (
                <>
                  <strong style={{ color: 'var(--st-ult)' }}>
                    正在为「{pendingUltActor.name}」终结技选择目标
                  </strong>
                  <span>直接点击上方高亮卡片即可释放，按 Esc 取消</span>
                </>
              ) : prompt?.kind === 'ultimate_window' ? (
                <>
                  <strong style={{ color: 'var(--st-ult)' }}>终结技就绪 · AV {state.av.toFixed(2)}</strong>
                  <span>
                    {prompt.ready_ults.map((u) => u.actor).join(' / ')} 能量已满 — 点角色头像/快捷键 1-4 插大，或按 Space 憋大
                  </span>
                </>
              ) : prompt?.kind === 'auto_turn' ? (
                <>
                  <strong>
                    即将行动：{prompt.actor}（{prompt.is_memosprite ? '忆灵自动行动' : '自动行动'}）
                  </strong>
                  <span>可先点击满能量角色的终结技抢先开大，或按 Space 执行行动</span>
                </>
              ) : (
                <>
                  <strong>
                    {currentActorName} 的{prompt?.kind === 'insert_action' ? '连动 / 忆灵回合' : '回合'}
                  </strong>
                  <span>
                    {prompt?.kind === 'turn_action'
                      ? `第 ${prompt.turn_index} 动 · AV ${state.av.toFixed(2)} · Q 普攻${prompt.skill_locked ? '' : ' / E 战技'} / A D 切目标`
                      : `AV ${state.av.toFixed(2)}`}
                  </span>
                </>
              )}
            </div>

            {/* 我方站位与实时能量/血条 */}
            <div className="ax-ally-row">
              {visibleAllies.map((al) => {
                const hpPct = Math.max(0, Math.min(100, (al.current_hp / al.max_hp) * 100));
                const enPct = al.max_energy > 0 ? Math.max(0, Math.min(100, (al.energy / al.max_energy) * 100)) : 0;
                const isUltCand = Boolean(pendingUltActor && pendingUltTargets.includes(al.name));
                const targeted = pendingUltActor ? false : selectedTarget === al.name;
                const isAtk = Boolean(activeEvent && !activeEvent.is_enemy && playingActor === al.name);
                const isHit = hitTargetSet.has(al.name);
                const alFlash = buffFlashUnits[al.name];
                const alToasts = buffToasts.filter((t) => t.unitName === al.name);
                const slotNum = !al.is_memosprite ? primaryAllies.indexOf(al) + 1 : 0;
                return (
                  <div
                    key={al.name}
                    ref={setUnitRef(al.name)}
                    data-unit-name={al.name}
                    className={`ax-ally-unit ${currentActorName === al.name ? 'is-active' : ''} ${
                      targeted ? 'is-targeted' : ''
                    } ${isUltCand ? 'is-ult-target-cand' : ''} ${isAtk ? 'is-attacking-enemy' : ''} ${isHit ? 'is-hit' : ''} ${
                      alFlash ? (alFlash === 'debuff' ? 'is-debuff-flash' : 'is-buff-flash') : ''
                    } ${!al.alive ? 'is-down' : ''}`}
                    onClick={() => {
                      if (pendingUltActor && isUltCand && !manualBusy) {
                        const actor = pendingUltActor.name;
                        setPendingUltActor(null);
                        submitAllyUltCast(actor, al.name);
                        return;
                      }
                      if (allTargetsForUnit.includes(al.name)) setSelectedTarget(al.name);
                    }}
                  >
                    {(alToasts.length > 0 || (activeEvent && !activeEvent.is_enemy && playingActor === al.name && activeEvent.draw_result)) && (
                      <div className="ax-buff-toast-stack" aria-hidden="true">
                        {activeEvent && !activeEvent.is_enemy && playingActor === al.name && activeEvent.draw_result === 'grand_prize' && (
                          <span className="ax-buff-toast is-grand-prize">🎉 出大奖！</span>
                        )}
                        {activeEvent && !activeEvent.is_enemy && playingActor === al.name && activeEvent.draw_result === 'minor_prize' && (
                          <span className="ax-buff-toast is-minor-prize">小奖</span>
                        )}
                        {alToasts.map((t) => (
                          <span
                            key={t.id}
                            className={`ax-buff-toast ${t.isDebuff ? 'is-debuff' : 'is-buff'}`}
                            style={{ animationDelay: `${t.delayMs}ms` }}
                          >
                            {t.isDebuff ? '▼' : '▲'} {t.label}
                          </span>
                        ))}
                      </div>
                    )}
                    <div
                      onClick={(e) => {
                        if (!pendingUltActor && al.can_ult && al.alive && canFireAllyUltNow) {
                          e.stopPropagation();
                          handleTriggerAllyUlt(al);
                        }
                      }}
                      style={{
                        cursor:
                          pendingUltActor && isUltCand
                            ? 'pointer'
                            : !pendingUltActor && al.can_ult && al.alive && canFireAllyUltNow
                              ? 'pointer'
                              : undefined,
                      }}
                      title={
                        pendingUltActor && isUltCand
                          ? `点击对 ${al.name} 释放「${pendingUltActor.name}」终结技`
                          : al.can_ult
                            ? `点击释放 ${al.name} 终结技`
                            : undefined
                      }
                    >
                      <AvatarMedallion
                        name={al.name}
                        element={al.element}
                        size={52}
                        ultReady={al.can_ult}
                      />
                    </div>
                    <div style={{ display: 'flex', alignItems: 'center', gap: 6 }}>
                      <strong style={{ fontSize: 13 }}>{al.name}</strong>
                      {al.is_memosprite && <span className="ax-stage-chip">忆灵</span>}
                      {slotNum >= 1 && slotNum <= 4 && <span className="ax-hotkey-badge">{slotNum}</span>}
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

                      {(al.max_energy > 0 || al.uses_special_sp || (al.extra_special_sp ?? 0) > 0) && (
                        <>
                          <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center' }}>
                            <span>{al.uses_special_sp ? '特殊充能' : '能量'}</span>
                            <span
                              style={{ color: al.can_ult || al.uses_special_sp ? 'var(--st-ult)' : undefined }}
                              title={
                                (al.extra_special_sp ?? 0) > 0
                                  ? `当前 ${Math.round(al.energy)} + 溢出/隐藏分 ${Math.round(al.extra_special_sp!)} = 总计 ${Math.round(al.energy + al.extra_special_sp!)}`
                                  : undefined
                              }
                            >
                              {Math.round(al.energy)}/{Math.round(al.max_energy)}
                              {(al.extra_special_sp ?? 0) > 0 && (
                                <span className="ax-extra-sp-badge">+{Math.round(al.extra_special_sp!)}</span>
                              )}
                            </span>
                          </div>
                          <div className="ax-meter-track">
                            <div
                              className={`ax-meter-fill is-energy ${al.uses_special_sp ? 'is-special-sp' : ''} ${
                                al.can_ult ? 'is-full' : ''
                              }`}
                              style={{ width: `${enPct}%` }}
                            />
                          </div>
                        </>
                      )}

                      {(() => {
                        const fieldDots = pickKeyFieldDots(al.modifiers, al.name, 2);
                        if (fieldDots.length === 0) return null;
                        return (
                          <div className="ax-stack-row" style={{ marginTop: 2 }}>
                            {fieldDots.map((f) => {
                              const k = `${al.name}::${f.modName}`;
                              const prevMax = maxDotTurnsRef.current.get(k) ?? 0;
                              const maxDots =
                                prevMax > 0
                                  ? Math.max(prevMax, f.rem)
                                  : Math.max(f.rem, 3);
                              maxDotTurnsRef.current.set(k, maxDots);
                              return (
                                <span
                                  key={f.key}
                                  className="ax-field-dot-pill"
                                  title={`${f.label}：剩余 ${f.rem} 回合（点击查看全部 Buff）`}
                                  onClick={(e) => {
                                    e.stopPropagation();
                                    setInspectModsUnit(al);
                                  }}
                                >
                                  <span className="ax-field-dot-label">{f.label}</span>
                                  <span className="ax-field-dots" aria-label={`剩余 ${f.rem} 回合`}>
                                    {Array.from({ length: maxDots }).map((_, i) => (
                                      <span
                                        key={i}
                                        className={`ax-field-dot ${i < f.rem ? 'is-filled' : ''}`}
                                      />
                                    ))}
                                  </span>
                                </span>
                              );
                            })}
                          </div>
                        );
                      })()}

                      {(() => {
                        const stacks = pickKeyStackMods(al.modifiers, 3);
                        const hasBoostMod = stacks.some((s) => s.label === '爆点');
                        const boostPts = Math.round(al.boost_points ?? 0);
                        const showBoostBadge = boostPts > 0 && !hasBoostMod;
                        if (stacks.length === 0 && !showBoostBadge) return null;
                        return (
                          <div className="ax-stack-row" style={{ marginTop: 2 }}>
                            {showBoostBadge && (
                              <span
                                className="ax-boost-pill"
                                title="爆点：施放战技时优先替代战技点消耗"
                              >
                                🔥 爆点 {boostPts}
                              </span>
                            )}
                            {stacks.map((s) => (
                              <span
                                key={s.key}
                                className="ax-stack-pill"
                                title={`${s.label} ${s.layer}/${s.maxLayer}（点击查看全部 Buff）`}
                                onClick={(e) => {
                                  e.stopPropagation();
                                  setInspectModsUnit(al);
                                }}
                              >
                                <span>{s.label}</span>
                                <span className="ax-stack-pill-cnt">×{s.layer}</span>
                              </span>
                            ))}
                          </div>
                        );
                      })()}
                    </div>

                    {al.can_ult && al.alive && canFireAllyUltNow && (
                      <button
                        type="button"
                        className="ax-stage-btn is-ult"
                        style={{ height: 26, padding: '0 10px', fontSize: 11.5, width: '100%', justifyContent: 'center' }}
                        disabled={manualBusy}
                        onClick={(e) => {
                          e.stopPropagation();
                          handleTriggerAllyUlt(al);
                        }}
                      >
                        <Zap size={12} /> {pendingUltActor?.name === al.name ? '选择大招目标...' : '释放终结技'}
                      </button>
                    )}

                    <button
                      type="button"
                      className="ax-stage-btn"
                      style={{ height: 24, padding: '0 10px', fontSize: 11, width: '100%', justifyContent: 'center' }}
                      title={`共 ${al.modifiers.length} 项（含内部状态）`}
                      onClick={(e) => {
                        e.stopPropagation();
                        setInspectModsUnit(al);
                      }}
                    >
                      <Shield size={11} /> 状态 ({al.modifiers.filter((m) => m.is_visible && m.display_name).length})
                    </button>
                  </div>
                );
              })}
            </div>
          </div>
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
            <span style={{ fontSize: 11.5, color: 'var(--st-muted)' }}>
              {manualBusy ? (
                <span style={{ color: 'var(--st-ult)' }}>结算推进中...</span>
              ) : (
                '快捷键：Q 普攻 · E 战技 · 1-4 大招 · A/D 切目标 · Space 跳过/继续'
              )}
            </span>
          </div>

          {pendingUltActor && (pendingUltActor.ult_candidates?.length ?? 0) > 0 && (
            <div
              style={{
                display: 'flex',
                alignItems: 'center',
                justifyContent: 'space-between',
                flexWrap: 'wrap',
                gap: 8,
                padding: '8px 12px',
                borderRadius: 10,
                border: '1.5px solid var(--st-ult)',
                background: 'var(--st-panel-2)',
              }}
            >
              <div style={{ display: 'flex', alignItems: 'center', flexWrap: 'wrap', gap: 8 }}>
                <strong style={{ fontSize: 12.5, color: 'var(--st-ult)' }}>
                  <Zap size={13} style={{ verticalAlign: '-2px', marginRight: 4 }} />
                  为「{pendingUltActor.name}」终结技选择目标：
                </strong>
                {(pendingUltActor.ult_candidates ?? []).map((tgt) => (
                  <button
                    key={tgt}
                    type="button"
                    className="ax-stage-btn is-ult"
                    style={{ height: 28, fontSize: 12 }}
                    disabled={manualBusy}
                    onClick={() => {
                      const actor = pendingUltActor.name;
                      setPendingUltActor(null);
                      submitAllyUltCast(actor, tgt);
                    }}
                  >
                    {tgt}
                  </button>
                ))}
              </div>
              <button
                type="button"
                className="ax-stage-btn"
                style={{ height: 28, fontSize: 12 }}
                onClick={() => setPendingUltActor(null)}
              >
                取消
              </button>
            </div>
          )}

          {prompt?.kind === 'auto_turn' && (
            <div className="ax-cmd-row" style={{ justifyContent: 'space-between' }}>
              <span style={{ fontSize: 12.5, color: 'var(--st-muted)' }}>
                {prompt.actor} 为自动行动单位（不消耗战技点）。如需抢先开大，直接点上方高亮角色或按 1-4。
              </span>
              <button
                type="button"
                className="ax-stage-btn is-skill is-cmd-lg"
                disabled={manualBusy}
                onClick={() => {
                  skipPlayback();
                  void submitManualDecision({ kind: 'proceed' });
                }}
              >
                继续（执行 {prompt.actor} 行动） <span className="ax-hotkey-badge">Space</span>
              </button>
            </div>
          )}

          {(prompt?.kind === 'turn_action' || prompt?.kind === 'insert_action') && (
            <div className="ax-cmd-row">
              <div style={{ display: 'flex', flexWrap: 'wrap', alignItems: 'center', gap: 8 }}>
                <span style={{ fontSize: 12.5, color: 'var(--st-muted)' }}>
                  {prompt.skill_targets.length === 0 && prompt.basic_targets.length > 0 ? '普攻目标：' : '目标：'}
                </span>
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

              <div style={{ display: 'flex', flexWrap: 'wrap', gap: 10 }}>
                <button
                  type="button"
                  className="ax-stage-btn is-basic is-cmd-lg"
                  disabled={manualBusy}
                  onClick={handleBasicClick}
                >
                  {prompt.in_continuous_hold ? '施放强普' : '普攻'}{' '}
                  <span className="ax-hotkey-badge">Q</span>
                </button>
                {!prompt.skill_locked && (
                  <button
                    type="button"
                    className="ax-stage-btn is-skill is-cmd-lg"
                    disabled={manualBusy || !prompt.can_skill}
                    onPointerDown={(e) => {
                      if (e.button !== 0 || manualBusy || !prompt.can_skill) return;
                      startSkillHold(prompt.actor);
                    }}
                    onPointerUp={stopSkillHold}
                    onPointerLeave={stopSkillHold}
                    onPointerCancel={stopSkillHold}
                  >
                    {prompt.in_continuous_hold && prompt.can_skill ? '继续战技 (长按连抽)' : '战技'}{' '}
                    {!prompt.can_skill
                      ? '(战技点不足)'
                      : prompt.kind === 'turn_action' && prompt.sp_cost === 0
                        ? '(不耗点)'
                        : ''}{' '}
                    <span className="ax-hotkey-badge">E</span>
                  </button>
                )}
                {prompt.kind === 'insert_action' && prompt.allow_stop && (
                  <button
                    type="button"
                    className="ax-stage-btn is-cmd-lg"
                    disabled={manualBusy}
                    onClick={() => {
                      skipPlayback();
                      void submitManualDecision({
                        kind: 'insert',
                        actor: prompt.actor,
                        action: 'stop',
                      });
                    }}
                  >
                    结束连段
                  </button>
                )}
              </div>
            </div>
          )}

          {prompt?.kind === 'ultimate_window' && (
            <div className="ax-cmd-row" style={{ justifyContent: 'space-between' }}>
              <span style={{ fontSize: 12.5, color: 'var(--st-muted)' }}>
                点击上方高亮角色在当前 AV ({state.av.toFixed(2)}) 插大；暂不施放则继续推进，憋大期间不会重复弹窗。
              </span>
              <button
                type="button"
                className="ax-stage-btn is-cmd-lg"
                disabled={manualBusy}
                onClick={() => {
                  skipPlayback();
                  void submitManualDecision({ kind: 'ult', casts: [] });
                }}
              >
                继续（暂不施放 / 憋大） <span className="ax-hotkey-badge">Space</span>
              </button>
            </div>
          )}

          {manualStepData?.status === 'finished' && (
            <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center', flexWrap: 'wrap', gap: 10 }}>
              <span style={{ fontSize: 13 }}>
                已完成手动排轴（共记录 {manualDecisions.length} 次手操决策）。可点击右上角「保存方案回行动轴」同步结果。
              </span>
            </div>
          )}
        </footer>

        {/* 折叠战斗日志 */}
        <div className="ax-stage-log">
          <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center' }}>
            <strong style={{ cursor: 'pointer' }} onClick={() => setLogOpen((v) => !v)}>
              实时战斗日志 ({visibleBattleLog.length} 步) {logOpen ? '▾' : '▸'}
            </strong>
          </div>
          {logOpen && (
            <div className="ax-stage-log-list">
              {visibleBattleLog
                .slice(-24)
                .reverse()
                .map((row) => {
                  const skillType = resolveSkillType(row);
                  const skillLabel = formatBattleSkillLabel(row.skill_name, row.action_type, row.skill_display_name);
                  const showType = shouldShowSkillTypeBadge(skillLabel, skillType);
                  return (
                    <div key={row.seq} className={`ax-stage-log-row ${row.is_enemy ? 'is-enemy' : ''}`}>
                      <span className="ax-stage-log-entry">
                        <code>#{row.seq}</code> [{row.av.toFixed(1)} AV] {row.actor} · {skillLabel}
                        {showType && skillType && (
                          <span className={`ax-stage-skill-type is-${skillType.tone}`}>
                            {skillType.label}
                          </span>
                        )}
                        {row.draw_result === 'grand_prize' && (
                          <span className="ax-draw-badge is-grand">🎉 大奖</span>
                        )}
                        {row.draw_result === 'minor_prize' && (
                          <span className="ax-draw-badge is-minor">小奖</span>
                        )}
                        {row.targets && row.targets.length > 0 && (
                          <span style={{ opacity: 0.78 }}>→ {row.targets.join(' / ')}</span>
                        )}
                      </span>
                      {row.damage > 0 && (
                        <strong style={{ color: row.is_enemy ? 'var(--st-enemy)' : 'var(--st-ult)' }}>
                          {Math.round(row.damage).toLocaleString()}
                        </strong>
                      )}
                    </div>
                  );
                })}
            </div>
          )}
        </div>
      </section>

      {/* 状态 / Buff 检查浮窗（仅展示游戏内官方可见状态，完全隐藏内部状态） */}
      {inspectModsUnit && (() => {
        const visibleMods = inspectModsUnit.modifiers.filter((m) => m.is_visible && m.display_name);
        return (
          <div className="ax-modal-backdrop" onClick={() => setInspectModsUnit(null)}>
            <div className="ax-modal" style={{ width: 'min(540px, 100%)' }} onClick={(e) => e.stopPropagation()}>
              <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center' }}>
                <strong style={{ fontSize: 15 }}>
                  {inspectModsUnit.name} · 战斗状态 ({visibleMods.length})
                </strong>
                <button type="button" className="ax-btn is-ghost is-sm" onClick={() => setInspectModsUnit(null)}>
                  <X size={15} />
                </button>
              </div>
              <div style={{ display: 'grid', gap: 8, maxHeight: 420, overflowY: 'auto' }}>
                {visibleMods.length === 0 ? (
                  <span style={{ color: 'var(--ax-ink-muted)', fontSize: 13 }}>当前无游戏内可见状态。</span>
                ) : (
                  visibleMods.map((m, idx) => {
                    const st = formatStatusTypeLabel(m.status_type);
                    const desc = cleanStatusDesc(m.desc);
                    return (
                      <div key={`v-${idx}`} className="ax-reason-item" style={{ display: 'grid', gap: 4 }}>
                        <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center', gap: 8 }}>
                          <span style={{ display: 'inline-flex', alignItems: 'center', gap: 6, flexWrap: 'wrap' }}>
                            <strong>{m.display_name}</strong>
                            <span className={`ax-status-tag ${st.cls}`}>{st.label}</span>
                            {m.can_dispel && <span className="ax-status-tag is-dispel">可解除</span>}
                          </span>
                          <span className="ax-badge">
                            {m.max_layer > 1 ? `${m.layer}/${m.max_layer} 层 · ` : ''}
                            {m.life_time !== null ? `剩余 ${m.life_time}T` : '常驻'}
                          </span>
                        </div>
                        {desc && (
                          <div style={{ fontSize: 12, color: 'var(--ax-ink)', opacity: 0.86, lineHeight: 1.45 }}>
                            {desc}
                          </div>
                        )}
                        <span style={{ fontSize: 11, color: 'var(--ax-ink-muted)' }}>来源：{m.caster}</span>
                      </div>
                    );
                  })
                )}
              </div>
            </div>
          </div>
        );
      })()}
    </div>
  );
};
