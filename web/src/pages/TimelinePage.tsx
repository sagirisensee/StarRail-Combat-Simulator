import React, { useEffect, useMemo, useRef, useState } from 'react';
import {
  Activity,
  CheckCircle2,
  ChevronDown,
  ChevronRight,
  Download,
  GripVertical,
  Lock,
  Play,
  RotateCcw,
  ShieldAlert,
  Sparkles,
  Swords,
  Unlock,
  UploadCloud,
} from 'lucide-react';
import { ActionInspectorPanel, type InspectorTab } from '../components/ActionInspectorPanel';
import { AvatarMedallion } from '../components/AvatarMedallion';
import { DamageOverviewCard, MEMBER_SLOT_COLORS } from '../components/DamageOverviewCard';
import { OptimizerDrawer } from '../components/OptimizerDrawer';
import { OptimizeDiffModal } from '../components/OptimizeDiffModal';
import { QuickActionPopover } from '../components/QuickActionPopover';
import { SensitivityModal } from '../components/SensitivityModal';
import {
  SCORING_MODE_DESCRIPTIONS,
  challengeModeLabel,
  defaultScoringModeForChallenge,
  formatActionTarget,
  resolveSkillType,
  scoringModeLabel,
  shouldShowSkillTypeBadge,
} from '../lib/dict';
import { useWorkspace } from '../state/workspace';
import type {
  LogMeta,
  MemberPlan,
  OptimizeResult,
  RotationPlan,
  ScoringMode,
  TimelineAction,
  UltAnchor,
} from '../types';

type FilterKind = 'operable' | 'ally_turn' | 'ult' | 'all' | 'followup' | 'enemy' | 'system' | 'aha';
type TimelineAxisTab = 'old' | 'new';
type TimelineSideRef = 'active' | 'old' | 'new';

const ActionTargetBadge: React.FC<{ item: TimelineAction; teamNames: string[] }> = ({ item, teamNames }) => {
  const info = formatActionTarget(item, teamNames);
  const toneClass =
    info.scope === 'all_enemies' || info.scope === 'all_allies'
      ? 'is-aoe'
      : info.scope === 'blast'
        ? 'is-blast'
        : info.isAllyTarget
          ? 'is-ally'
          : info.scope === 'self'
            ? 'is-self'
            : 'is-single';
  return (
    <span className={`ax-act-target-pill ${toneClass}`} title={info.tooltip}>
      {info.badgeText}
    </span>
  );
};

interface PassiveMergeGroup {
  lead: TimelineAction;
  items: TimelineAction[];
  count: number;
  totalDamage: number;
}

type AvTimelineSegment =
  | { kind: 'operable'; item: TimelineAction }
  | { kind: 'passive_cluster'; key: string; groups: PassiveMergeGroup[]; totalCount: number; totalDamage: number };

interface CleanGapData {
  key: string;
  isOpening: boolean;
  avStart: number;
  avEnd: number;
  totalCount: number;
  totalDamage: number;
  enemyCount: number;
  allyAutoCount: number;
  systemCount: number;
  ahaCount: number;
  groups: PassiveMergeGroup[];
  items: TimelineAction[];
}

type CleanCycleEntry =
  | { kind: 'wave_banner'; key: string; wave: number }
  | { kind: 'hidden_gap'; key: string; gap: CleanGapData }
  | { kind: 'av_operable'; key: string; avKey: string; av: number; items: TimelineAction[]; hasUlt: boolean };

interface CleanAllyCycleBlock {
  cycle: number;
  endAv: number;
  operableCount: number;
  passiveCount: number;
  entries: CleanCycleEntry[];
}

function isOperableAction(item: TimelineAction): boolean {
  if (typeof item.operable === 'boolean') return item.operable;
  return item.side === 'ally' && Boolean(item.turn_index_for_actor || item.ult_index_for_actor);
}

function displayActorName(item: TimelineAction): string {
  if (item.actor === '__LEVEL__') return '关卡机制';
  if (item.actor.startsWith('BattleEvent_')) return item.is_aha ? '阿哈时刻' : '场地机制';
  return item.actor;
}

function cleanEnemyName(name: string): string {
  return name.replace(/_\d+$/, '');
}

function isUltEvent(item: TimelineAction): boolean {
  return (item.side === 'ally' && Boolean(item.ult_index_for_actor)) || (item.is_ult && !item.is_enemy);
}

function computeUltTimingMap(fullTimeline: TimelineAction[]): Map<number, string> {
  const map = new Map<number, string>();
  for (let i = 0; i < fullTimeline.length; i += 1) {
    const u = fullTimeline[i];
    if (!isOperableAction(u) || !isUltEvent(u)) continue;

    let prevOp: TimelineAction | null = null;
    let prevOpIdx = -1;
    let prevEnemy: TimelineAction | null = null;
    let prevEnemyIdx = -1;
    let prevAuto: TimelineAction | null = null;
    let prevAutoIdx = -1;

    for (let j = i - 1; j >= 0; j -= 1) {
      const item = fullTimeline[j];
      if (item.wave !== u.wave || Math.abs(item.av - u.av) > 0.06) break;
      if (prevOp === null && isOperableAction(item)) {
        prevOp = item;
        prevOpIdx = j;
      } else if (prevEnemy === null && (item.is_enemy || item.side === 'enemy')) {
        prevEnemy = item;
        prevEnemyIdx = j;
      } else if (prevAuto === null && !isOperableAction(item) && (item.side === 'ally' || item.is_aha)) {
        prevAuto = item;
        prevAutoIdx = j;
      }
    }

    let nextTurn: TimelineAction | null = null;
    for (let k = i + 1; k < fullTimeline.length; k += 1) {
      const item = fullTimeline[k];
      if (item.wave !== u.wave || Math.abs(item.av - u.av) > 0.06) break;
      if (isOperableAction(item) && item.turn_index_for_actor !== null) {
        nextTurn = item;
        break;
      }
    }

    let firstInWaveOnlySys = u.wave > 1;
    if (firstInWaveOnlySys) {
      for (let j = i - 1; j >= 0; j -= 1) {
        const item = fullTimeline[j];
        if (item.wave !== u.wave) break;
        if (item.side !== 'system') {
          firstInWaveOnlySys = false;
          break;
        }
      }
    }

    let label: string;
    if (prevOp !== null && prevEnemyIdx < prevOpIdx) {
      if (prevOp.ult_index_for_actor) {
        label = `${prevOp.actor}第 ${prevOp.ult_index_for_actor} 次大后开`;
      } else if (prevOp.turn_index_for_actor) {
        label = `${prevOp.actor}第 ${prevOp.turn_index_for_actor} 动后开`;
      } else {
        label = `${prevOp.actor}行动后开`;
      }
    } else if (prevOp === null && u.av <= 0.06) {
      label = nextTurn ? `${nextTurn.actor}第 ${nextTurn.turn_index_for_actor} 动前开` : '开战即开';
    } else if (firstInWaveOnlySys) {
      label = nextTurn
        ? `第 ${u.wave} 波 · ${nextTurn.actor}第 ${nextTurn.turn_index_for_actor} 动前开`
        : `进入第 ${u.wave} 波即开`;
    } else if (nextTurn !== null) {
      label = prevEnemy
        ? `${cleanEnemyName(prevEnemy.actor)}后 · ${nextTurn.actor}第 ${nextTurn.turn_index_for_actor} 动前开`
        : `${nextTurn.actor}第 ${nextTurn.turn_index_for_actor} 动前开`;
    } else if (prevEnemy !== null) {
      label = `${cleanEnemyName(prevEnemy.actor)}行动后开`;
    } else if (prevAuto !== null && prevAutoIdx >= 0) {
      label = prevAuto.is_aha ? '阿哈时刻后开' : `${displayActorName(prevAuto)}行动后开`;
    } else {
      let nearEnemy: TimelineAction | null = null;
      let lastOp: TimelineAction | null = null;
      for (let j = i - 1; j >= 0; j -= 1) {
        const item = fullTimeline[j];
        if (item.wave !== u.wave) break;
        if (nearEnemy === null && (item.is_enemy || item.side === 'enemy') && u.av - item.av <= 1.0) {
          nearEnemy = item;
          break;
        }
        if (lastOp === null && isOperableAction(item)) {
          lastOp = item;
          break;
        }
      }
      if (nearEnemy) {
        label = `${cleanEnemyName(nearEnemy.actor)}行动后开`;
      } else if (lastOp?.ult_index_for_actor) {
        label = `${lastOp.actor}第 ${lastOp.ult_index_for_actor} 次大后（${u.av.toFixed(1)} AV）`;
      } else if (lastOp?.turn_index_for_actor) {
        label = `${lastOp.actor}第 ${lastOp.turn_index_for_actor} 动后（${u.av.toFixed(1)} AV）`;
      } else {
        label = `${u.av.toFixed(1)} AV 开`;
      }
    }

    map.set(u.seq, label);
  }
  return map;
}

function mergeHiddenGapItems(items: TimelineAction[]): PassiveMergeGroup[] {
  const groups: PassiveMergeGroup[] = [];
  for (const row of items) {
    const prev = groups[groups.length - 1];
    if (
      prev &&
      prev.lead.damage <= 0 &&
      row.damage <= 0 &&
      prev.lead.av.toFixed(1) === row.av.toFixed(1) &&
      prev.lead.side === row.side &&
      displayActorName(prev.lead) === displayActorName(row) &&
      prev.lead.skill_name === row.skill_name
    ) {
      prev.items.push(row);
      prev.count += 1;
    } else {
      groups.push({
        lead: row,
        items: [row],
        count: 1,
        totalDamage: Math.max(0, row.damage),
      });
    }
  }
  return groups;
}

function buildCleanAllyCycles(fullTimeline: TimelineAction[]): CleanAllyCycleBlock[] {
  const byCycle = new Map<number, TimelineAction[]>();
  for (const item of fullTimeline) {
    const arr = byCycle.get(item.cycle) ?? [];
    arr.push(item);
    byCycle.set(item.cycle, arr);
  }

  let seenAnyOperable = false;
  let lastWave: number | null = null;
  let gapCounter = 0;

  return Array.from(byCycle.entries()).map(([cycle, list]) => {
    const entries: CleanCycleEntry[] = [];
    let pendingHidden: TimelineAction[] = [];

    const flushHidden = (isOpeningHint: boolean) => {
      if (!pendingHidden.length) return;
      gapCounter += 1;
      const items = pendingHidden;
      pendingHidden = [];
      let enemyCount = 0;
      let allyAutoCount = 0;
      let systemCount = 0;
      let ahaCount = 0;
      let totalDamage = 0;
      for (const it of items) {
        if (it.damage > 0) totalDamage += it.damage;
        if (it.is_aha) ahaCount += 1;
        else if (it.is_enemy || it.side === 'enemy') enemyCount += 1;
        else if (it.side === 'system') systemCount += 1;
        else allyAutoCount += 1;
      }
      entries.push({
        kind: 'hidden_gap',
        key: `gap-${cycle}-${items[0].seq}-${gapCounter}`,
        gap: {
          key: `gap-${cycle}-${items[0].seq}-${gapCounter}`,
          isOpening: isOpeningHint,
          avStart: items[0].av,
          avEnd: items[items.length - 1].av,
          totalCount: items.length,
          totalDamage,
          enemyCount,
          allyAutoCount,
          systemCount,
          ahaCount,
          groups: mergeHiddenGapItems(items),
          items,
        },
      });
    };

    const rawBuckets: Array<{ wave: number; avKey: string; av: number; rows: TimelineAction[] }> = [];
    for (const row of list) {
      const avKey = row.av.toFixed(1);
      const last = rawBuckets[rawBuckets.length - 1];
      if (last && last.wave === row.wave && last.avKey === avKey) {
        last.rows.push(row);
      } else {
        rawBuckets.push({ wave: row.wave, avKey, av: row.av, rows: [row] });
      }
    }

    rawBuckets.forEach((b, bi) => {
      if (lastWave !== null && b.wave !== lastWave) {
        flushHidden(cycle === 0 && !seenAnyOperable && b.av <= 0.06);
        entries.push({ kind: 'wave_banner', key: `wave-${cycle}-${b.wave}-${bi}`, wave: b.wave });
      }
      lastWave = b.wave;

      const firstOpIdx = b.rows.findIndex(isOperableAction);
      if (firstOpIdx === -1) {
        pendingHidden.push(...b.rows);
      } else {
        const opRows = b.rows.filter(isOperableAction);
        const nonOpBefore = b.rows.slice(0, firstOpIdx).filter((r) => !isOperableAction(r));
        const nonOpAfter = b.rows.slice(firstOpIdx + 1).filter((r) => !isOperableAction(r));
        if (nonOpBefore.length) {
          pendingHidden.push(...nonOpBefore);
        }
        const openingNow =
          cycle === 0 &&
          !seenAnyOperable &&
          pendingHidden.length > 0 &&
          pendingHidden[0].av <= 0.06;
        flushHidden(openingNow);

        seenAnyOperable = true;
        entries.push({
          kind: 'av_operable',
          key: `op-${cycle}-${b.avKey}-${bi}`,
          avKey: b.avKey,
          av: b.av,
          items: opRows,
          hasUlt: opRows.some(isUltEvent),
        });
        if (nonOpAfter.length) {
          pendingHidden.push(...nonOpAfter);
        }
      }
    });

    flushHidden(cycle === 0 && !seenAnyOperable && pendingHidden.length > 0 && pendingHidden[0].av <= 0.06);

    const operableCount = list.filter(isOperableAction).length;
    return {
      cycle,
      endAv: cycle === 0 ? 150 : 150 + cycle * 100,
      operableCount,
      passiveCount: list.length - operableCount,
      entries,
    };
  });
}

function matchesTimelineFilters(item: TimelineAction, filterKind: FilterKind, filterActor: string | null): boolean {
  if (filterActor && item.actor !== filterActor) return false;
  if (filterKind === 'operable') return isOperableAction(item);
  if (filterKind === 'ally_turn') return item.side === 'ally' && Boolean(item.turn_index_for_actor);
  if (filterKind === 'ult') return isUltEvent(item);
  if (filterKind === 'followup') return !isOperableAction(item) && item.side === 'ally';
  if (filterKind === 'enemy') return item.is_enemy || item.side === 'enemy';
  if (filterKind === 'system') return item.side === 'system' && !item.is_aha;
  if (filterKind === 'aha') return item.is_aha;
  return true;
}

function summarizeTimelineCounts(list: TimelineAction[]) {
  let operable = 0;
  let allyTurn = 0;
  let ult = 0;
  let followup = 0;
  let enemy = 0;
  let system = 0;
  let aha = 0;
  for (const item of list) {
    if (isOperableAction(item)) operable += 1;
    if (item.is_aha) {
      aha += 1;
    } else if (item.is_enemy || item.side === 'enemy') {
      enemy += 1;
    } else if (isUltEvent(item)) {
      ult += 1;
    } else if (item.side === 'ally' && Boolean(item.turn_index_for_actor)) {
      allyTurn += 1;
    } else if (item.side === 'system') {
      system += 1;
    } else if (item.side === 'ally') {
      followup += 1;
    }
  }
  return {
    all: list.length,
    operable,
    passive: list.length - operable,
    allyTurn,
    ult,
    followup,
    enemy,
    system,
    aha,
  };
}

function buildAvSegments(bucketKey: string, rows: TimelineAction[]): AvTimelineSegment[] {
  const segments: AvTimelineSegment[] = [];
  let passiveBuf: TimelineAction[] = [];

  const flushPassive = () => {
    if (!passiveBuf.length) return;
    const groups: PassiveMergeGroup[] = [];
    for (const row of passiveBuf) {
      const prev = groups[groups.length - 1];
      if (
        prev &&
        prev.lead.damage <= 0 &&
        row.damage <= 0 &&
        prev.lead.side === row.side &&
        displayActorName(prev.lead) === displayActorName(row) &&
        prev.lead.skill_name === row.skill_name
      ) {
        prev.items.push(row);
        prev.count += 1;
      } else {
        groups.push({
          lead: row,
          items: [row],
          count: 1,
          totalDamage: Math.max(0, row.damage),
        });
      }
    }
    const totalCount = passiveBuf.length;
    const totalDamage = groups.reduce((acc, g) => acc + g.totalDamage, 0);
    segments.push({
      kind: 'passive_cluster',
      key: `${bucketKey}-p${passiveBuf[0].seq}`,
      groups,
      totalCount,
      totalDamage,
    });
    passiveBuf = [];
  };

  for (const row of rows) {
    if (isOperableAction(row)) {
      flushPassive();
      segments.push({ kind: 'operable', item: row });
    } else {
      passiveBuf.push(row);
    }
  }
  flushPassive();
  return segments;
}

function groupByCycleAndAv(items: TimelineAction[]) {
  const byCycle = new Map<number, TimelineAction[]>();
  for (const item of items) {
    const arr = byCycle.get(item.cycle) ?? [];
    arr.push(item);
    byCycle.set(item.cycle, arr);
  }
  return Array.from(byCycle.entries()).map(([cycle, list]) => {
    const avBuckets: Array<{
      avKey: string;
      av: number;
      waveChange?: number;
      rows: TimelineAction[];
      operableCount: number;
      segments: AvTimelineSegment[];
    }> = [];
    let prevWave: number | null = null;
    for (const row of list) {
      const avKey = row.av.toFixed(1);
      const waveChange = prevWave !== null && row.wave !== prevWave ? row.wave : undefined;
      prevWave = row.wave;
      const last = avBuckets[avBuckets.length - 1];
      if (last && last.avKey === avKey && !waveChange) {
        last.rows.push(row);
        if (isOperableAction(row)) last.operableCount += 1;
      } else {
        avBuckets.push({
          avKey,
          av: row.av,
          waveChange,
          rows: [row],
          operableCount: isOperableAction(row) ? 1 : 0,
          segments: [],
        });
      }
    }
    let operableCount = 0;
    avBuckets.forEach((b, idx) => {
      operableCount += b.operableCount;
      b.segments = buildAvSegments(`${cycle}-${b.avKey}-${idx}`, b.rows);
    });
    const endAv = cycle === 0 ? 150 : 150 + cycle * 100;
    return {
      cycle,
      endAv,
      count: list.length,
      operableCount,
      passiveCount: list.length - operableCount,
      buckets: avBuckets,
    };
  });
}

function deriveCompactGainLabel(res: OptimizeResult, oldMeta: LogMeta | null): { improved: boolean; label: string } {
  const b = res.baseline_outcome;
  const o = res.optimized_outcome;
  const oldCleared = oldMeta ? (oldMeta.cleared ?? true) : b.cleared;
  const oldCycle = oldMeta ? oldMeta.final_cycle : b.final_cycle;
  const oldAv = oldMeta ? oldMeta.final_av : b.final_av;
  const oldDamage = oldMeta ? oldMeta.total_damage : b.total_damage;
  const cycDiff = o.final_cycle - oldCycle;
  const avDiff = o.final_av - oldAv;
  const dmgPct = oldDamage > 0 ? ((o.total_damage - oldDamage) / oldDamage) * 100 : 0;
  const parts: string[] = [];
  if (!oldCleared && o.cleared) parts.push('未通→通关');
  else if (oldCleared && !o.cleared) parts.push('通关→未通');
  if (cycDiff !== 0) parts.push(`${cycDiff < 0 ? cycDiff : `+${cycDiff}`} 轮`);
  if (Math.abs(avDiff) >= 0.05) parts.push(`${avDiff < 0 ? avDiff.toFixed(1) : `+${avDiff.toFixed(1)}`} AV`);
  if (Math.abs(dmgPct) >= 0.1) parts.push(`伤害 ${dmgPct > 0 ? `+${dmgPct.toFixed(1)}` : dmgPct.toFixed(1)}%`);
  if (parts.length === 0) {
    return { improved: false, label: '对比老轴：指标持平' };
  }
  const improved =
    !(oldCleared && !o.cleared) &&
    ((!oldCleared && o.cleared) ||
      cycDiff < 0 ||
      (cycDiff === 0 && avDiff < -0.05) ||
      (cycDiff === 0 && Math.abs(avDiff) <= 0.05 && dmgPct > 0.1));
  return { improved, label: `对比老轴：${parts.join(' · ')}` };
}

export const TimelinePage: React.FC = () => {
  const {
    backendOk,
    session,
    plan,
    simResult,
    simulating,
    optimizeResult,
    preOptimizeAxis,
    sensitivityReport,
    activeTimeline,
    activeDamageByOwner,
    activeHitsByOwner,
    activeDamageByType,
    activeMemberSummaries,
    activeRemainingEnemies,
    activeMeta,
    navigate,
    loadLogFile,
    loadDemoSession,
    simulateWithPlan,
    resetPlanToBaseline,
    applyPlanLock,
    adoptOptimizedPlan,
    runSensitivityCheck,
    exportTimeline,
    jumpToManualFromAction,
    startManualBattle,
  } = useWorkspace();

  const [filterKind, setFilterKind] = useState<FilterKind>('operable');
  const [filterActor, setFilterActor] = useState<string | null>(null);
  const [expandAllGaps, setExpandAllGaps] = useState(false);
  const [toggledGaps, setToggledGaps] = useState<Record<string, boolean>>({});
  const [axisTab, setAxisTab] = useState<TimelineAxisTab>('new');
  const [newAxisAdopted, setNewAxisAdopted] = useState(false);
  const [selectedRef, setSelectedRef] = useState<{ side: TimelineSideRef; seq: number } | null>(null);
  const [editingSeq, setEditingSeq] = useState<number | null>(null);
  const [collapsedCycles, setCollapsedCycles] = useState<Record<number, boolean>>({});
  const [inspectorTab, setInspectorTab] = useState<InspectorTab>('log');
  const [optimizerOpen, setOptimizerOpen] = useState(false);
  const [diffModalOpen, setDiffModalOpen] = useState(false);
  const [sensitivityOpen, setSensitivityOpen] = useState(false);
  const [sensitivityBusy, setSensitivityBusy] = useState(false);

  // 大招拖拽状态（芯片顺位条 + 时间轴卡片）
  const [dragOrderActor, setDragOrderActor] = useState<string | null>(null);
  const [overOrderActor, setOverOrderActor] = useState<string | null>(null);
  const [dragUltAction, setDragUltAction] = useState<TimelineAction | null>(null);
  const [dropHint, setDropHint] = useState<{ targetSeq: number; pos: 'before' | 'after'; label: string } | null>(null);
  const [dragNotice, setDragNotice] = useState<string | null>(null);
  const quickLogInputRef = useRef<HTMLInputElement>(null);
  const autoFreerunKeyRef = useRef<string | null>(null);

  // 载入新日志且本地服务在线时，自动用当前导入角色先跑一组默认 FreeRun 展示
  useEffect(() => {
    if (!session || !plan || !backendOk || simulating || simResult) return;
    if (!session.pre_battle_team.length) return;
    const key = `${session.meta.stage_id}:${session.meta.final_av}:${session.characters.map((c) => c.uid).join(',')}`;
    if (autoFreerunKeyRef.current === key) return;
    autoFreerunKeyRef.current = key;
    void simulateWithPlan(plan);
  }, [session, plan, backendOk, simulating, simResult, simulateWithPlan]);

  const handleQuickLogImport = async (files: FileList | null) => {
    const file = files?.[0];
    if (!file) return;
    const text = await file.text();
    autoFreerunKeyRef.current = null;
    await loadLogFile(text, file.name);
  };

  useEffect(() => {
    if (!dragNotice) return;
    const t = window.setTimeout(() => setDragNotice(null), 3500);
    return () => window.clearTimeout(t);
  }, [dragNotice]);

  useEffect(() => {
    setNewAxisAdopted(false);
    if (!optimizeResult) {
      setAxisTab('new');
    }
  }, [optimizeResult]);

  const showNewActive = Boolean(optimizeResult && axisTab === 'new' && newAxisAdopted);
  const currentSide: TimelineSideRef = !optimizeResult
    ? 'active'
    : axisTab === 'old'
      ? 'old'
      : showNewActive
        ? 'active'
        : 'new';

  const isLogSession = Boolean(session && session.source_kind !== 'vm');

  const oldAxisMeta = useMemo(
    () =>
      isLogSession
        ? session?.meta ?? null
        : preOptimizeAxis?.meta ?? session?.meta ?? optimizeResult?.baseline.meta ?? null,
    [isLogSession, optimizeResult?.baseline.meta, preOptimizeAxis?.meta, session?.meta],
  );
  const oldAxisTimeline = useMemo(
    () =>
      isLogSession
        ? session?.timeline ?? []
        : preOptimizeAxis?.timeline ?? session?.timeline ?? optimizeResult?.baseline.timeline ?? [],
    [isLogSession, optimizeResult?.baseline.timeline, preOptimizeAxis?.timeline, session?.timeline],
  );
  const oldAxisDamageByOwner = useMemo(
    () =>
      isLogSession
        ? session?.damage_by_owner ?? {}
        : preOptimizeAxis?.damage_by_owner ?? session?.damage_by_owner ?? activeDamageByOwner,
    [activeDamageByOwner, isLogSession, preOptimizeAxis?.damage_by_owner, session?.damage_by_owner],
  );
  const oldAxisDamageByType = useMemo(
    () =>
      isLogSession
        ? session?.damage_by_type ?? {}
        : preOptimizeAxis?.damage_by_type ?? session?.damage_by_type ?? activeDamageByType,
    [activeDamageByType, isLogSession, preOptimizeAxis?.damage_by_type, session?.damage_by_type],
  );
  const oldAxisSourceLabel = isLogSession || preOptimizeAxis?.source !== 'sim' ? '原日志实录' : '优化前仿真轴';

  const newAxisMeta = useMemo(
    () =>
      (newAxisAdopted && simResult ? simResult.meta : optimizeResult?.optimized.meta) ?? activeMeta,
    [activeMeta, newAxisAdopted, optimizeResult?.optimized.meta, simResult],
  );
  const newAxisTimeline = useMemo(
    () =>
      (newAxisAdopted && simResult ? simResult.timeline : optimizeResult?.optimized.timeline) ??
      activeTimeline,
    [activeTimeline, newAxisAdopted, optimizeResult?.optimized.timeline, simResult],
  );
  const newAxisDamageByOwner = useMemo(
    () =>
      (newAxisAdopted && simResult
        ? simResult.damage_by_owner
        : optimizeResult?.optimized.damage_by_owner) ?? activeDamageByOwner,
    [activeDamageByOwner, newAxisAdopted, optimizeResult?.optimized.damage_by_owner, simResult],
  );
  const newAxisDamageByType = useMemo(
    () =>
      (newAxisAdopted && simResult
        ? simResult.damage_by_type
        : optimizeResult?.optimized.damage_by_type) ?? activeDamageByType,
    [activeDamageByType, newAxisAdopted, optimizeResult?.optimized.damage_by_type, simResult],
  );

  const displayedTimeline = useMemo(() => {
    if (currentSide === 'old' && optimizeResult) return oldAxisTimeline;
    if (currentSide === 'new' && optimizeResult) return newAxisTimeline;
    return activeTimeline;
  }, [activeTimeline, currentSide, newAxisTimeline, oldAxisTimeline, optimizeResult]);

  const displayedMeta = useMemo(() => {
    if (currentSide === 'old' && optimizeResult) return oldAxisMeta;
    if (currentSide === 'new' && optimizeResult) return newAxisMeta;
    return activeMeta;
  }, [activeMeta, currentSide, newAxisMeta, oldAxisMeta, optimizeResult]);

  const displayedDamageByOwner = useMemo(() => {
    if (currentSide === 'old' && optimizeResult) return oldAxisDamageByOwner;
    if (currentSide === 'new' && optimizeResult) return newAxisDamageByOwner;
    return activeDamageByOwner;
  }, [activeDamageByOwner, currentSide, newAxisDamageByOwner, oldAxisDamageByOwner, optimizeResult]);

  const displayedDamageByType = useMemo(() => {
    if (currentSide === 'old' && optimizeResult) return oldAxisDamageByType;
    if (currentSide === 'new' && optimizeResult) return newAxisDamageByType;
    return activeDamageByType;
  }, [activeDamageByType, currentSide, newAxisDamageByType, oldAxisDamageByType, optimizeResult]);

  const currentEditPlan = useMemo(() => {
    if (currentSide === 'new' && optimizeResult) return optimizeResult.simplified_plan;
    return plan;
  }, [currentSide, optimizeResult, plan]);

  const canEditCurrentAxis = currentSide !== 'old';

  useEffect(() => {
    if (displayedTimeline.length && selectedRef === null) {
      const firstPref = displayedTimeline.find(isOperableAction) ?? displayedTimeline[0];
      setSelectedRef({
        side: currentSide,
        seq: firstPref.seq,
      });
    }
  }, [currentSide, displayedTimeline, selectedRef]);

  const charElementByName = useMemo(() => {
    const map: Record<string, string> = {};
    for (const ch of session?.characters ?? []) {
      map[ch.name] = ch.element;
    }
    return map;
  }, [session?.characters]);

  const teamNames = useMemo(() => (session?.characters ?? []).map((c) => c.name), [session?.characters]);
  const enemyNames = useMemo(() => session?.meta.enemy_names ?? [], [session?.meta.enemy_names]);

  const activeCounts = useMemo(() => summarizeTimelineCounts(activeTimeline), [activeTimeline]);
  const counts = useMemo(() => summarizeTimelineCounts(displayedTimeline), [displayedTimeline]);

  const ultTimingBySide = useMemo(() => {
    return {
      active: computeUltTimingMap(activeTimeline),
      old: optimizeResult ? computeUltTimingMap(oldAxisTimeline) : new Map<number, string>(),
      new: optimizeResult ? computeUltTimingMap(optimizeResult.optimized.timeline) : new Map<number, string>(),
    };
  }, [activeTimeline, oldAxisTimeline, optimizeResult]);

  const displayedUltTimingMap =
    currentSide === 'old'
      ? ultTimingBySide.old
      : currentSide === 'new'
        ? ultTimingBySide.new
        : ultTimingBySide.active;

  const isCleanAllyView = filterKind === 'operable' && !filterActor;

  const cleanAllyCycles = useMemo(
    () => (isCleanAllyView ? buildCleanAllyCycles(displayedTimeline) : []),
    [displayedTimeline, isCleanAllyView],
  );

  const filteredTimeline = useMemo(
    () => (isCleanAllyView ? [] : displayedTimeline.filter((item) => matchesTimelineFilters(item, filterKind, filterActor))),
    [displayedTimeline, filterActor, filterKind, isCleanAllyView],
  );

  // 按轮次分组 -> 再按同 AV 分组（用于自定义筛选/展开查看）
  const cycleGroups = useMemo(() => groupByCycleAndAv(filteredTimeline), [filteredTimeline]);

  const compactGain = useMemo(
    () => (optimizeResult ? deriveCompactGainLabel(optimizeResult, oldAxisMeta) : null),
    [oldAxisMeta, optimizeResult],
  );

  const selectedAction = useMemo(() => {
    if (selectedRef) {
      const pool =
        selectedRef.side === 'old' && optimizeResult
          ? oldAxisTimeline
          : selectedRef.side === 'new' && optimizeResult
            ? optimizeResult.optimized.timeline
            : activeTimeline;
      const found = pool.find((a) => a.seq === selectedRef.seq);
      if (found) return found;
    }
    return displayedTimeline[0] ?? activeTimeline[0] ?? null;
  }, [activeTimeline, displayedTimeline, oldAxisTimeline, optimizeResult, selectedRef]);

  const lockCount =
    Object.keys(currentEditPlan?.lock?.actions ?? {}).length + Object.keys(currentEditPlan?.lock?.ults ?? {}).length;

  const isActionLocked = (item: TimelineAction): boolean => {
    if (!currentEditPlan?.lock) return false;
    if (item.turn_index_for_actor && (currentEditPlan.lock.actions?.[item.actor] ?? 0) >= item.turn_index_for_actor) {
      return true;
    }
    if (item.ult_index_for_actor && (currentEditPlan.lock.ults?.[item.actor] ?? 0) >= item.ult_index_for_actor) {
      return true;
    }
    return false;
  };

  if (!session || !activeMeta || !plan) {
    return (
      <div className="ax-card" style={{ padding: 36, textAlign: 'center', display: 'grid', gap: 14, justifyItems: 'center' }}>
        <input
          ref={quickLogInputRef}
          type="file"
          accept=".jsonl,.txt,.log"
          style={{ display: 'none' }}
          onChange={(e) => {
            void handleQuickLogImport(e.target.files);
            e.target.value = '';
          }}
        />
        <Activity size={36} color="var(--ax-rose)" />
        <h3 style={{ margin: 0 }}>尚未载入战斗日志</h3>
        <p style={{ margin: 0, color: 'var(--ax-ink-muted)', maxWidth: 460 }}>
          请先导入你的战斗日志（.jsonl）开始排轴；如果想先体验页面功能，也可以手动加载内置通关演示轴。
        </p>
        <div style={{ display: 'flex', flexWrap: 'wrap', gap: 10, justifyContent: 'center' }}>
          <button
            type="button"
            className="ax-btn is-primary"
            onClick={() => quickLogInputRef.current?.click()}
          >
            <UploadCloud size={14} /> 导入日志 (.jsonl)
          </button>
          <button type="button" className="ax-btn" onClick={() => navigate('upload')}>
            前往导入页
          </button>
          <button type="button" className="ax-btn is-ghost" onClick={() => loadDemoSession()}>
            加载内置演示轴
          </button>
        </div>
      </div>
    );
  }

  const resolvedEditPlan: RotationPlan = currentEditPlan ?? plan;

  const effectiveUltOrder = (() => {
    const ord = [...(resolvedEditPlan.ult_order ?? [])];
    for (const nm of teamNames) {
      if (!ord.includes(nm)) ord.push(nm);
    }
    return ord;
  })();

  const applyEditedPlan = (nextPlan: RotationPlan, notice?: string) => {
    setEditingSeq(null);
    setSelectedRef(null);
    if (currentSide === 'new') setNewAxisAdopted(true);
    if (notice) setDragNotice(notice);
    void simulateWithPlan(nextPlan);
  };

  const handleReorderUltOrderChip = (srcActor: string, dstActor: string) => {
    setDragOrderActor(null);
    setOverOrderActor(null);
    if (!canEditCurrentAxis || simulating || srcActor === dstActor) return;
    const nextOrder = effectiveUltOrder.filter((n) => n !== srcActor);
    const dstIdx = nextOrder.indexOf(dstActor);
    nextOrder.splice(dstIdx < 0 ? nextOrder.length : dstIdx, 0, srcActor);
    applyEditedPlan(
      { ...resolvedEditPlan, ult_order: nextOrder },
      `大招顺位已调整：${nextOrder.join(' → ')}`,
    );
  };

  const buildDropLabel = (target: TimelineAction, pos: 'before' | 'after'): string => {
    if (target.ult_index_for_actor) {
      return pos === 'before'
        ? `调到 ${target.actor} 第 ${target.ult_index_for_actor} 大之前先开`
        : `调到 ${target.actor} 第 ${target.ult_index_for_actor} 大之后再开`;
    }
    if (target.turn_index_for_actor) {
      return pos === 'before'
        ? `放到 ${target.actor} 第 ${target.turn_index_for_actor} 动前开大`
        : `放到 ${target.actor} 第 ${target.turn_index_for_actor} 动后开大`;
    }
    return pos === 'before' ? `移到 ${displayActorName(target)} 之前` : `移到 ${displayActorName(target)} 之后`;
  };

  const handleDropUltCardOnTarget = (target: TimelineAction, pos: 'before' | 'after') => {
    const dragged = dragUltAction;
    setDragUltAction(null);
    setDropHint(null);
    if (!dragged || !canEditCurrentAxis || simulating || dragged.seq === target.seq) return;
    const uIdxNum = dragged.ult_index_for_actor;
    if (!uIdxNum) return;
    const uIdxKey = String(uIdxNum);

    const reorderOrder = (src: string, dst: string, place: 'before' | 'after'): string[] => {
      if (src === dst) return [...effectiveUltOrder];
      const next = effectiveUltOrder.filter((n) => n !== src);
      const dstPos = next.indexOf(dst);
      const insertAt = dstPos < 0 ? next.length : place === 'before' ? dstPos : dstPos + 1;
      next.splice(insertAt, 0, src);
      return next;
    };

    const setActorUltDelay = (
      basePlan: RotationPlan,
      actorName: string,
      anchor: UltAnchor | null,
      nextOrder?: string[],
    ): RotationPlan => {
      const exists = basePlan.members.some((m) => m.member === actorName);
      const updater = (mp: MemberPlan): MemberPlan => {
        const nextDelays: Record<string, UltAnchor> = { ...(mp.ult_delays ?? {}) };
        if (anchor === null) delete nextDelays[uIdxKey];
        else nextDelays[uIdxKey] = anchor;
        return { ...mp, ult_delays: nextDelays };
      };
      const nextMembers = exists
        ? basePlan.members.map((m) => (m.member === actorName ? updater({ ...m }) : m))
        : [...basePlan.members, updater({ member: actorName, rotation: 'skill-every-3' })];
      return {
        ...basePlan,
        ult_order: nextOrder ?? basePlan.ult_order,
        members: nextMembers,
      };
    };

    const actionLabel = buildDropLabel(target, pos);

    if (target.ult_index_for_actor) {
      const nextOrder = reorderOrder(dragged.actor, target.actor, pos);
      const targetMemberPlan = resolvedEditPlan.members.find((m) => m.member === target.actor);
      const targetAnchor = targetMemberPlan?.ult_delays?.[String(target.ult_index_for_actor)];
      let nextAnchor: UltAnchor | null = null;
      if (pos === 'before') {
        if (targetAnchor && !targetAnchor.hold_never) {
          nextAnchor = { ...targetAnchor };
        } else {
          nextAnchor = null;
        }
      } else if (dragged.actor !== target.actor) {
        nextAnchor = {
          window: 'after_ultimate',
          actor: target.actor,
          action: target.ult_index_for_actor,
        };
      }
      const nextPlan = setActorUltDelay(resolvedEditPlan, dragged.actor, nextAnchor, nextOrder);
      applyEditedPlan(nextPlan, `已${actionLabel}并重算`);
      return;
    }

    if (target.turn_index_for_actor) {
      const anchor: UltAnchor = {
        window: pos === 'before' ? 'turn_begin' : target.is_extra ? 'after_action' : 'turn_end',
        actor: target.actor,
        action: target.turn_index_for_actor,
      };
      const nextPlan = setActorUltDelay(resolvedEditPlan, dragged.actor, anchor);
      applyEditedPlan(nextPlan, `已${actionLabel}并重算`);
    }
  };

  const effChallengeMode = activeMeta.challenge_mode ?? session.meta.challenge_mode ?? 'Other';
  const effScoringMode = (
    activeMeta.scoring_mode ??
    session.meta.scoring_mode ??
    defaultScoringModeForChallenge(effChallengeMode)
  ) as ScoringMode;
  const effChallengeLabel = activeMeta.challenge_mode_label ?? challengeModeLabel(effChallengeMode);
  const effScoringLabel = activeMeta.scoring_mode_label ?? scoringModeLabel(effScoringMode);
  const showMocWaveAv =
    effScoringMode === 'moc_cycle' &&
    activeMeta.final_wave_av !== undefined &&
    (activeMeta.wave_avs?.length ?? 0) > 1;

  return (
    <div className="ax-tl-page">
      {/* 顶部队伍与全局控制栏 */}
      <section className="ax-card ax-tl-toolbar">
        <div className="ax-tl-party">
          <div className="ax-tl-party-avatars">
            {session.characters.map((ch) => (
              <AvatarMedallion
                key={ch.uid}
                name={ch.name}
                element={ch.element}
                size={34}
                eidolon={ch.eidolon}
              />
            ))}
          </div>
          <div style={{ display: 'flex', flexDirection: 'column', gap: 2 }}>
            <div style={{ display: 'flex', alignItems: 'center', gap: 6, flexWrap: 'wrap' }}>
              <strong style={{ fontSize: 13.5 }}>
                {activeMeta.stage_name} · {activeMeta.final_cycle}T / {activeMeta.final_av.toFixed(2)} AV
              </strong>
              <span
                className="ax-badge is-brand"
                style={{ fontSize: 11 }}
                title={SCORING_MODE_DESCRIPTIONS[effScoringMode] ?? ''}
              >
                {effChallengeLabel} · {effScoringLabel}
              </span>
            </div>
            <span style={{ fontSize: 12, color: 'var(--ax-ink-muted)' }}>
              {activeCounts.operable} 可操作 / {activeTimeline.length} 事件 · {activeMeta.ult_count} 次终结技 · 总伤{' '}
              {Math.round(activeMeta.total_damage).toLocaleString()}
              {showMocWaveAv ? ` · 末波 ${activeMeta.final_wave_av!.toFixed(1)} AV` : ''}
              {simResult ? ' · 已按当前 Plan 重算' : ' · 原日志实录'}
            </span>
          </div>
        </div>

        <div className="ax-tl-actions">
          <input
            ref={quickLogInputRef}
            type="file"
            accept=".jsonl,.txt"
            style={{ display: 'none' }}
            onChange={(e) => {
              void handleQuickLogImport(e.target.files);
              e.target.value = '';
            }}
          />
          <button
            type="button"
            className="ax-btn is-sm"
            onClick={() => quickLogInputRef.current?.click()}
            title="直接导入新的 .jsonl 战斗日志"
          >
            <UploadCloud size={14} />
            导入日志
          </button>
          <button
            type="button"
            className="ax-btn is-sm"
            disabled={!backendOk || !session.pre_battle_team.length}
            onClick={() => {
              navigate('battle');
              void startManualBattle();
            }}
          >
            <Swords size={14} />
            手动排轴
          </button>
          <button
            type="button"
            className="ax-btn is-sm is-brand"
            disabled={!backendOk || !session.pre_battle_team.length}
            onClick={() => setOptimizerOpen(true)}
          >
            <Sparkles size={14} />
            自动优化排轴
          </button>
          <button
            type="button"
            className="ax-btn is-sm"
            disabled={!backendOk || simulating || !session.pre_battle_team.length}
            onClick={() => {
              setSensitivityOpen(true);
              setSensitivityBusy(true);
              void runSensitivityCheck().finally(() => setSensitivityBusy(false));
            }}
          >
            <ShieldAlert size={14} />
            受击敏感度
          </button>
          <button type="button" className="ax-btn is-sm" onClick={() => exportTimeline('md')} title="导出当前行动轴 Markdown">
            <Download size={13} />
            导出当前轴
          </button>
          <button type="button" className="ax-btn is-sm" onClick={() => void resetPlanToBaseline()}>
            <RotateCcw size={13} />
            还原初始轴
          </button>
          <button
            type="button"
            className="ax-btn is-sm is-primary"
            disabled={!backendOk || simulating || !session.pre_battle_team.length}
            onClick={() => void simulateWithPlan(plan)}
          >
            <Play size={13} />
            {simulating ? '计算中...' : '重新计算行动轴'}
          </button>
        </div>
      </section>

      {/* feifeifox 风格 4 人队伍速览条（星魂 / 光锥叠影 / 局内速度 / 动·大·额外） */}
      <section className="ax-ff-team-strip">
        {session.characters.map((ch, idx) => {
          const ms = activeMemberSummaries.find((m) => m.name === ch.name);
          const slotColor = MEMBER_SLOT_COLORS[idx % MEMBER_SLOT_COLORS.length];
          const spd = ms?.in_battle_speed ?? ch.stats.spd.total;
          const turnCnt = ms?.turn_count ?? displayedTimeline.filter((t) => t.actor === ch.name && t.turn_index_for_actor).length;
          const ultCnt = ms?.ult_count ?? displayedTimeline.filter((t) => t.actor === ch.name && t.ult_index_for_actor).length;
          const extraCnt = ms?.extra_count ?? 0;
          return (
            <div key={`${ch.uid}-${ch.slot}`} className="ax-ff-team-mini">
              <span className="ax-ff-team-mini-slot" style={{ background: slotColor }}>
                {idx + 1}
              </span>
              <AvatarMedallion
                name={ch.name}
                avatarId={ch.uid}
                element={ch.element}
                size={40}
                eidolon={ch.eidolon}
              />
              <div className="ax-ff-team-mini-body">
                <div className="ax-ff-team-mini-top">
                  <strong>{ch.name}</strong>
                  <span className="ax-ff-eido-pill">{ch.eidolon} 魂</span>
                  {ch.enhanced && <span className="ax-badge is-brand" style={{ fontSize: 10 }}>强化版</span>}
                </div>
                <div className="ax-ff-team-mini-sub">
                  {ch.light_cone ? (
                    <>
                      光锥 {ch.light_cone.name} <b>叠{ch.light_cone.rank}</b>
                    </>
                  ) : (
                    '未装备光锥'
                  )}
                </div>
                <div className="ax-ff-team-mini-stats">
                  <span>
                    <b>{spd.toFixed(1)}</b> 速
                  </span>
                  <span className="ax-ff-spd-pill">{ms ? '局内' : '面板'}</span>
                  <span>
                    <b>{turnCnt}</b> 动
                  </span>
                  <span>
                    <b>{ultCnt}</b> 大
                  </span>
                  {extraCnt > 0 && (
                    <span>
                      <b>{extraCnt}</b> 额外
                    </span>
                  )}
                </div>
              </div>
            </div>
          );
        })}
      </section>

      {/* feifeifox 风格伤害总览与堆叠占比卡（总伤 / 每100AV / 150AV内 / 最高爆发窗口 / 未打完剩余血量） */}
      <DamageOverviewCard
        totalDamage={(displayedMeta ?? activeMeta).total_damage}
        finalAv={(displayedMeta ?? activeMeta).final_av}
        damageIn150Av={(displayedMeta ?? activeMeta).damage_in_150av}
        peak150Av={(displayedMeta ?? activeMeta).peak_150av_damage}
        damageByOwner={displayedDamageByOwner}
        hitsByOwner={currentSide === 'old' ? undefined : activeHitsByOwner}
        damageByType={displayedDamageByType}
        teamOrder={teamNames}
        cleared={(displayedMeta ?? activeMeta).cleared}
        remainingEnemies={currentSide === 'old' ? undefined : activeRemainingEnemies}
      />

      {/* 主双栏：左侧纵轴 + 右侧 Sticky 审查台 */}
      <div className="ax-tl-workspace">
        <section className="ax-card ax-tl-main-card">
          <div className="ax-tl-header">
            <div style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
              <strong style={{ fontSize: 15 }}>行动轴</strong>
              <span className="ax-badge">
                {(displayedMeta ?? activeMeta).final_av.toFixed(1)} AV 内 {counts.operable} 可操作 / {counts.all} 事件 ·{' '}
                {(displayedMeta ?? activeMeta).ult_count} 终结技
              </span>
              {lockCount > 0 && (
                <button
                  type="button"
                  className="ax-badge is-brand"
                  style={{ cursor: 'pointer' }}
                  onClick={() => void applyPlanLock(undefined)}
                  title="点击清除全部 PlanLock 前缀锁"
                >
                  <Lock size={11} /> 已锁 {lockCount} 项 (点击解锁)
                </button>
              )}
            </div>

            <div className="ax-tl-filters">
              {(
                [
                  ['operable', `我方行动 ${counts.operable}`],
                  ['ally_turn', `普/战 ${counts.allyTurn}`],
                  ['ult', `终结技 ${counts.ult}`],
                  ['all', `全部展开 ${counts.all}`],
                  ['followup', `忆灵·追击 ${counts.followup}`],
                  ['enemy', `敌方 ${counts.enemy}`],
                  ...(counts.system > 0 ? [['system', `机制 ${counts.system}`]] : []),
                  ...(counts.aha > 0 ? [['aha', `阿哈 ${counts.aha}`]] : []),
                ] as Array<[FilterKind, string]>
              ).map(([fk, label]) => (
                <button
                  key={fk}
                  type="button"
                  className={`ax-filter-pill ${filterKind === fk ? 'is-active' : ''}`}
                  onClick={() => setFilterKind(fk)}
                >
                  {label}
                </button>
              ))}

              {isCleanAllyView && counts.passive > 0 && (
                <button
                  type="button"
                  className={`ax-density-toggle ${expandAllGaps ? 'is-active' : ''}`}
                  onClick={() => {
                    setExpandAllGaps((prev) => !prev);
                    setToggledGaps({});
                  }}
                  title="展开或收起穿插在我方行动之间的怪物、忆灵与机制事件"
                >
                  {expandAllGaps ? '收起中间非操作事件' : `展开中间非操作 (${counts.passive})`}
                </button>
              )}

              <span style={{ fontSize: 12, color: 'var(--ax-ink-muted)', marginLeft: 4 }}>只看</span>
              {session.characters.map((ch) => (
                <button
                  key={ch.uid}
                  type="button"
                  className={`ax-avatar-filter ${filterActor === ch.name ? 'is-active' : ''}`}
                  onClick={() => setFilterActor((prev) => (prev === ch.name ? null : ch.name))}
                  title={`仅查看 ${ch.name}`}
                >
                  <AvatarMedallion name={ch.name} element={ch.element} size={28} />
                </button>
              ))}
            </div>
          </div>

          {optimizeResult && (
            <div className="ax-view-switch">
              <div className="ax-view-pills">
                <button
                  type="button"
                  className={`ax-view-pill ${axisTab === 'old' ? 'is-active' : ''}`}
                  title="老轴严格保留为您原来的原始日志/重算轴（不做 Free-Run 改写）"
                  onClick={() => {
                    setEditingSeq(null);
                    setAxisTab('old');
                    setSelectedRef(null);
                  }}
                >
                  老轴 (
                  {!(oldAxisMeta?.cleared ?? true) ? '未通 · ' : ''}
                  {oldAxisMeta?.final_cycle ?? optimizeResult.baseline_outcome.final_cycle}T /{' '}
                  {(oldAxisMeta?.final_av ?? optimizeResult.baseline_outcome.final_av).toFixed(1)} AV
                  {optimizeResult.scoring_mode === 'moc_cycle' &&
                  oldAxisMeta?.final_wave_av !== undefined &&
                  (oldAxisMeta.wave_avs?.length ?? 0) > 1
                    ? ` · 末波 ${oldAxisMeta.final_wave_av.toFixed(1)}`
                    : ''}
                  {' '}· {Math.round(oldAxisMeta?.total_damage ?? optimizeResult.baseline_outcome.total_damage).toLocaleString()})
                </button>
                <button
                  type="button"
                  className={`ax-view-pill ${axisTab === 'new' ? 'is-active' : ''}`}
                  onClick={() => {
                    setEditingSeq(null);
                    setAxisTab('new');
                    setSelectedRef(null);
                  }}
                >
                  新轴 (
                  {!(newAxisMeta?.cleared ?? true) ? '未通 · ' : ''}
                  {newAxisMeta?.final_cycle ?? optimizeResult.optimized_outcome.final_cycle}T /{' '}
                  {(newAxisMeta?.final_av ?? optimizeResult.optimized_outcome.final_av).toFixed(1)} AV
                  {optimizeResult.scoring_mode === 'moc_cycle' &&
                  newAxisMeta?.final_wave_av !== undefined &&
                  (newAxisMeta.wave_avs?.length ?? 0) > 1
                    ? ` · 末波 ${newAxisMeta.final_wave_av.toFixed(1)}`
                    : ''}
                  {' '}· {Math.round(newAxisMeta?.total_damage ?? optimizeResult.optimized_outcome.total_damage).toLocaleString()})
                </button>
                {compactGain && (
                  <button
                    type="button"
                    className={`ax-badge ${compactGain.improved ? 'is-good' : ''}`}
                    style={{ cursor: 'pointer' }}
                    onClick={() => setDiffModalOpen(true)}
                    title="点击查看新轴相对老轴的具体排轴改动"
                  >
                    {compactGain.label} · 查看改动 ›
                  </button>
                )}
              </div>
              {newAxisAdopted ? (
                <span className="ax-badge is-good">✓ 已采纳新轴</span>
              ) : (
                <button
                  type="button"
                  className="ax-btn is-sm is-primary"
                  onClick={() => {
                    setEditingSeq(null);
                    setAxisTab('new');
                    setNewAxisAdopted(true);
                    setSelectedRef(null);
                    void adoptOptimizedPlan();
                  }}
                >
                  <CheckCircle2 size={13} />
                  采纳新轴
                </button>
              )}
            </div>
          )}

          {/* 全局大招顺位（拖拽排序芯片条） */}
          {effectiveUltOrder.length > 1 && (
            <div className="ax-ult-order-bar">
              <div className="ax-ult-order-label" title="同 AV 满能终结技按此先后顺位抢断；也可直接在下方拖拽金色终结技卡片">
                <span>大招顺位</span>
                <span className="ax-ult-order-hint">拖拽调整先后</span>
              </div>
              <div className="ax-ult-order-chips">
                {effectiveUltOrder.map((actorName, idx) => {
                  const canDragChip = canEditCurrentAxis && !simulating && backendOk && session.pre_battle_team.length > 0;
                  return (
                    <div
                      key={actorName}
                      draggable={canDragChip}
                      className={[
                        'ax-ult-order-chip',
                        dragOrderActor === actorName ? 'is-dragging' : '',
                        overOrderActor === actorName && dragOrderActor && dragOrderActor !== actorName ? 'is-over' : '',
                      ]
                        .filter(Boolean)
                        .join(' ')}
                      onDragStart={(e) => {
                        if (!canDragChip) return;
                        setDragOrderActor(actorName);
                        setDragUltAction(null);
                        setDropHint(null);
                        e.dataTransfer.effectAllowed = 'move';
                        e.dataTransfer.setData('text/plain', actorName);
                      }}
                      onDragOver={(e) => {
                        if (!dragOrderActor || dragOrderActor === actorName) return;
                        e.preventDefault();
                        e.dataTransfer.dropEffect = 'move';
                        setOverOrderActor(actorName);
                      }}
                      onDragLeave={() => {
                        if (overOrderActor === actorName) setOverOrderActor(null);
                      }}
                      onDrop={(e) => {
                        e.preventDefault();
                        if (dragOrderActor) handleReorderUltOrderChip(dragOrderActor, actorName);
                      }}
                      onDragEnd={() => {
                        setDragOrderActor(null);
                        setOverOrderActor(null);
                      }}
                    >
                      {canDragChip && <GripVertical size={12} className="ax-chip-grip" />}
                      <span className="ax-chip-rank">{idx + 1}</span>
                      <AvatarMedallion name={actorName} element={charElementByName[actorName]} size={20} />
                      <span>{actorName}</span>
                    </div>
                  );
                })}
              </div>
              {dragNotice && <span className="ax-badge is-brand">{dragNotice}</span>}
            </div>
          )}

          {isCleanAllyView ? (
            /* 默认主轴：仅突出我方行动（含终结技何时开时机标签），中间非操作事件折叠并可点击展开 */
            cleanAllyCycles.map((grp) => {
              const isCollapsed = Boolean(collapsedCycles[grp.cycle]);
              const sideKey: TimelineSideRef = currentSide;

              const renderOperableCard = (item: TimelineAction) => {
                const locked = canEditCurrentAxis && isActionLocked(item);
                const editable = canEditCurrentAxis && isOperableAction(item);
                const isSelected =
                  selectedAction?.seq === item.seq &&
                  (selectedRef?.side ?? currentSide) === sideKey;
                const skillType = resolveSkillType(item);
                const ultItem = isUltEvent(item);
                const ultTiming = ultItem ? displayedUltTimingMap.get(item.seq) : undefined;
                const turnTone =
                  item.action_type === 'BPSkill' ||
                  item.action_type === 'Skill' ||
                  item.action_type === '战技' ||
                  item.action_type === '强化战技' ||
                  skillType?.tone === 'skill'
                    ? 'skill'
                    : 'basic';

                const cardDraggable = Boolean(editable && ultItem && !locked && !simulating && backendOk && session.pre_battle_team.length > 0);
                const isDraggingThis = dragUltAction?.seq === item.seq;
                const dropOnThis = dropHint?.targetSeq === item.seq ? dropHint : null;

                const cardClasses = [
                  'ax-act-card',
                  'is-operable',
                  isSelected ? 'is-selected' : '',
                  ultItem ? 'is-ult' : '',
                  locked ? 'is-locked' : '',
                  cardDraggable ? 'is-draggable' : '',
                  isDraggingThis ? 'is-dragging' : '',
                ]
                  .filter(Boolean)
                  .join(' ');

                return (
                  <div
                    key={`${sideKey}-${item.seq}`}
                    className="ax-act-drop-wrap"
                    onDragOver={(e) => {
                      if (!dragUltAction || dragUltAction.seq === item.seq || !canEditCurrentAxis) return;
                      e.preventDefault();
                      e.dataTransfer.dropEffect = 'move';
                      const rect = e.currentTarget.getBoundingClientRect();
                      const pos: 'before' | 'after' = e.clientY - rect.top < rect.height / 2 ? 'before' : 'after';
                      const label = buildDropLabel(item, pos);
                      if (!dropHint || dropHint.targetSeq !== item.seq || dropHint.pos !== pos) {
                        setDropHint({ targetSeq: item.seq, pos, label });
                      }
                    }}
                    onDragLeave={(e) => {
                      if (dropHint?.targetSeq === item.seq && !e.currentTarget.contains(e.relatedTarget as Node)) {
                        setDropHint(null);
                      }
                    }}
                    onDrop={(e) => {
                      if (!dragUltAction || dragUltAction.seq === item.seq || !canEditCurrentAxis) return;
                      e.preventDefault();
                      const rect = e.currentTarget.getBoundingClientRect();
                      const pos: 'before' | 'after' = e.clientY - rect.top < rect.height / 2 ? 'before' : 'after';
                      handleDropUltCardOnTarget(item, pos);
                    }}
                  >
                    {dropOnThis?.pos === 'before' && (
                      <div className="ax-drop-line is-before">
                        <span>{dropOnThis.label}</span>
                      </div>
                    )}
                    <div
                      draggable={cardDraggable}
                      onDragStart={(e) => {
                        if (!cardDraggable) return;
                        setEditingSeq(null);
                        setDragOrderActor(null);
                        setDragUltAction(item);
                        e.dataTransfer.effectAllowed = 'move';
                        e.dataTransfer.setData('text/plain', String(item.seq));
                      }}
                      onDragEnd={() => {
                        setDragUltAction(null);
                        setDropHint(null);
                      }}
                      className={cardClasses}
                      onClick={() => {
                        setSelectedRef({ side: sideKey, seq: item.seq });
                        if (editable) {
                          setEditingSeq((prev) => (prev === item.seq ? null : item.seq));
                        } else {
                          setEditingSeq(null);
                        }
                      }}
                    >
                      <div className="ax-act-left">
                        {cardDraggable && (
                          <span
                            className="ax-drag-handle"
                            title="拖拽此终结技卡片调整施放顺序或前移/延后到某动前后"
                            onClick={(e) => e.stopPropagation()}
                          >
                            <GripVertical size={14} />
                          </span>
                        )}
                        <AvatarMedallion
                          name={item.actor}
                          element={charElementByName[item.actor]}
                          size={38}
                          ultReady={ultItem}
                        />
                        <div className="ax-act-info" style={{ gap: 4 }}>
                          <div className="ax-act-title">
                            <span>{displayActorName(item)}</span>
                            {ultItem && <span className="ax-ult-label">· 终结技</span>}
                            {ultItem ? (
                              <span className="ax-act-skill-sub">
                                {item.skill_name}
                                {item.ult_index_for_actor ? ` · 第 ${item.ult_index_for_actor} 大` : ''}
                              </span>
                            ) : (
                              <span className="ax-act-skill-sub">{item.skill_name}</span>
                            )}
                          </div>
                          <div className="ax-act-sub" style={{ alignItems: 'center' }}>
                            {ultItem && ultTiming ? (
                              <span className="ax-ult-timing-pill">{ultTiming}</span>
                            ) : item.turn_index_for_actor ? (
                              <span className={`ax-turn-pill is-${turnTone}`}>
                                {skillType?.label ?? (turnTone === 'skill' ? '战技' : '普攻')} · 第{' '}
                                {item.turn_index_for_actor} 动
                              </span>
                            ) : null}
                            <ActionTargetBadge item={item} teamNames={teamNames} />
                            <span style={{ opacity: 0.72 }}>#{item.seq}</span>
                          </div>
                        </div>
                      </div>

                      <div className="ax-act-right">
                        {item.damage > 0 && (
                          <span className="ax-act-dmg">{Math.round(item.damage).toLocaleString()}</span>
                        )}
                        {editable && (
                          <button
                            type="button"
                            className={`ax-lock-btn ${locked ? 'is-locked' : ''}`}
                            title={locked ? '已纳入 PlanLock 前缀锁' : '点击打开快捷操作与前缀锁'}
                            onClick={(e) => {
                              e.stopPropagation();
                              setSelectedRef({ side: sideKey, seq: item.seq });
                              setEditingSeq((prev) => (prev === item.seq ? null : item.seq));
                            }}
                          >
                            {locked ? <Lock size={13} /> : <Unlock size={13} />}
                          </button>
                        )}
                      </div>
                    </div>
                    {dropOnThis?.pos === 'after' && (
                      <div className="ax-drop-line is-after">
                        <span>{dropOnThis.label}</span>
                      </div>
                    )}

                    {editingSeq === item.seq && editable && (
                      <QuickActionPopover
                        action={item}
                        plan={resolvedEditPlan}
                        teamNames={teamNames}
                        enemyNames={enemyNames}
                        busy={simulating}
                        onApplyPlan={(nextPlan) => {
                          setEditingSeq(null);
                          setNewAxisAdopted(true);
                          setSelectedRef(null);
                          void simulateWithPlan(nextPlan);
                        }}
                        onLockHere={(nextLock) => {
                          if (currentSide === 'new') {
                            setNewAxisAdopted(true);
                            void simulateWithPlan({ ...resolvedEditPlan, lock: nextLock });
                          } else {
                            void applyPlanLock(nextLock);
                          }
                        }}
                        onClose={() => setEditingSeq(null)}
                      />
                    )}
                  </div>
                );
              };

              return (
                <div key={`clean-${grp.cycle}`} className="ax-cycle-block">
                  <div
                    className="ax-cycle-head"
                    role="button"
                    tabIndex={0}
                    onClick={() => setCollapsedCycles((prev) => ({ ...prev, [grp.cycle]: !prev[grp.cycle] }))}
                    onKeyDown={(e) => {
                      if (e.key === 'Enter') {
                        setCollapsedCycles((prev) => ({ ...prev, [grp.cycle]: !prev[grp.cycle] }));
                      }
                    }}
                  >
                    <div style={{ display: 'flex', alignItems: 'center', gap: 6 }}>
                      {isCollapsed ? <ChevronRight size={15} /> : <ChevronDown size={15} />}
                      <strong>
                        第 {grp.cycle + 1} 轮 ({grp.cycle}T)
                      </strong>
                      <span>
                        {grp.operableCount} 张
                        {grp.passiveCount > 0 ? ` · 折叠 ${grp.passiveCount} 条非操作` : ''}
                      </span>
                    </div>
                    <span>到 {grp.endAv} AV</span>
                  </div>

                  {!isCollapsed &&
                    grp.entries.map((entry) => {
                      if (entry.kind === 'wave_banner') {
                        return (
                          <div key={entry.key} className="ax-wave-banner">
                            波次切换 · 进入第 {entry.wave} 波
                          </div>
                        );
                      }

                      if (entry.kind === 'av_operable') {
                        return (
                          <div key={entry.key} className="ax-av-group">
                            <div className={`ax-av-rail ${entry.hasUlt ? 'is-has-ult' : ''}`}>
                              <span className="ax-av-num">{entry.av.toFixed(1)}</span>
                              {entry.items.length > 1 && (
                                <span className="ax-av-sim">同时 {entry.items.length}</span>
                              )}
                            </div>
                            <div className="ax-av-cards">{entry.items.map(renderOperableCard)}</div>
                          </div>
                        );
                      }

                      const gap = entry.gap;
                      const isExpanded =
                        gap.key in toggledGaps ? Boolean(toggledGaps[gap.key]) : expandAllGaps;
                      const gapSelected =
                        (selectedRef?.side ?? currentSide) === sideKey &&
                        gap.items.some((it) => it.seq === selectedAction?.seq);
                      const summaryParts: string[] = [];
                      if (gap.allyAutoCount > 0) summaryParts.push(`忆灵/自动 ${gap.allyAutoCount}`);
                      if (gap.enemyCount > 0) summaryParts.push(`敌方 ${gap.enemyCount}`);
                      if (gap.systemCount > 0) summaryParts.push(`机制 ${gap.systemCount}`);
                      if (gap.ahaCount > 0) summaryParts.push(`阿哈 ${gap.ahaCount}`);
                      const toggleGap = () =>
                        setToggledGaps((prev) => ({ ...prev, [gap.key]: !isExpanded }));

                      return (
                        <div key={entry.key} className="ax-av-group is-gap-row">
                          <div className="ax-av-rail">
                            {gap.isOpening && <span className="ax-av-num">0.0</span>}
                          </div>
                          <div className="ax-av-cards">
                            {!isExpanded ? (
                              gap.isOpening ? (
                                <button
                                  type="button"
                                  className={`ax-gap-opening-btn ${gapSelected ? 'is-selected' : ''}`}
                                  onClick={toggleGap}
                                >
                                  <div style={{ display: 'flex', flexDirection: 'column', gap: 2, textAlign: 'left' }}>
                                    <strong style={{ fontSize: 13 }}>开局 / 进场效果</strong>
                                    <span style={{ fontSize: 11.5, color: 'var(--ax-ink-muted)' }}>
                                      {gap.totalCount} 条进场与 0 AV 事件 · 点击展开明细
                                    </span>
                                  </div>
                                  <span className="ax-gap-chevron">
                                    {gap.totalDamage > 0 && (
                                      <span className="ax-passive-dmg" style={{ marginRight: 6 }}>
                                        {Math.round(gap.totalDamage).toLocaleString()}
                                      </span>
                                    )}
                                    <ChevronRight size={14} />
                                  </span>
                                </button>
                              ) : (
                                <button
                                  type="button"
                                  className={`ax-gap-expand-bar ${gapSelected ? 'is-selected' : ''}`}
                                  onClick={toggleGap}
                                >
                                  <span className="ax-passive-fold-left">
                                    <ChevronRight size={12} />
                                    <span>展开中间 {gap.totalCount} 条非操作事件</span>
                                    {summaryParts.length > 0 && (
                                      <span className="ax-passive-fold-actors">
                                        ({summaryParts.join(' · ')})
                                      </span>
                                    )}
                                  </span>
                                  {gap.totalDamage > 0 && (
                                    <span className="ax-passive-dmg">
                                      {Math.round(gap.totalDamage).toLocaleString()}
                                    </span>
                                  )}
                                </button>
                              )
                            ) : (
                              <div className="ax-passive-cluster">
                                <button
                                  type="button"
                                  className="ax-passive-collapse-head"
                                  onClick={toggleGap}
                                >
                                  <ChevronDown size={11} />
                                  <span>
                                    收起{gap.isOpening ? '开局 / 进场效果' : '中间非操作事件'} (×{gap.totalCount})
                                    {summaryParts.length > 0 ? ` · ${summaryParts.join(' / ')}` : ''}
                                  </span>
                                </button>
                                {gap.groups.map((pg) => {
                                  const lead = pg.lead;
                                  const dotTone = lead.is_aha
                                    ? 'aha'
                                    : lead.is_enemy || lead.side === 'enemy'
                                      ? 'enemy'
                                      : lead.side === 'system'
                                        ? 'system'
                                        : 'followup';
                                  const isSelected =
                                    (selectedRef?.side ?? currentSide) === sideKey &&
                                    pg.items.some((x) => x.seq === selectedAction?.seq);
                                  const skillType = resolveSkillType(lead);
                                  const showType = shouldShowSkillTypeBadge(lead.skill_name, skillType);
                                  const lastSeq = pg.items[pg.items.length - 1].seq;
                                  const pTgt = formatActionTarget(lead, teamNames);
                                  const showPTgt = lead.targets.length > 0 || pTgt.isAoE || pTgt.scope === 'self';
                                  return (
                                    <div
                                      key={`${sideKey}-${lead.seq}`}
                                      className={[
                                        'ax-passive-row',
                                        `is-${dotTone}`,
                                        isSelected ? 'is-selected' : '',
                                      ]
                                        .filter(Boolean)
                                        .join(' ')}
                                      onClick={() => {
                                        setEditingSeq(null);
                                        setSelectedRef({ side: sideKey, seq: lead.seq });
                                      }}
                                    >
                                      <div className="ax-passive-left">
                                        <span className="ax-passive-av">{lead.av.toFixed(1)}</span>
                                        <span className={`ax-passive-dot is-${dotTone}`} />
                                        {showType && skillType && (
                                          <span className={`ax-skill-type is-compact is-${skillType.tone}`}>
                                            {skillType.label}
                                          </span>
                                        )}
                                        <span className="ax-passive-actor">{displayActorName(lead)}</span>
                                        <span className="ax-passive-skill">{lead.skill_name}</span>
                                        {showPTgt && (
                                          <span className="ax-passive-target" title={pTgt.tooltip}>
                                            → {pTgt.badgeText}
                                          </span>
                                        )}
                                        {pg.count > 1 && <span className="ax-passive-count">×{pg.count}</span>}
                                        <span className="ax-passive-seq">
                                          #{lead.seq}
                                          {pg.count > 1 ? `–#${lastSeq}` : ''}
                                        </span>
                                      </div>
                                      {lead.damage > 0 && (
                                        <span className="ax-passive-dmg">
                                          {Math.round(lead.damage).toLocaleString()}
                                        </span>
                                      )}
                                    </div>
                                  );
                                })}
                              </div>
                            )}
                          </div>
                        </div>
                      );
                    })}
                </div>
              );
            })
          ) : (
            /* 单轴纵轴轮次分组列表（展开查看或指定人物/分类筛选时使用） */
            cycleGroups.map((grp) => {
              const isCollapsed = Boolean(collapsedCycles[grp.cycle]);
              const sideKey: TimelineSideRef = currentSide;
              return (
                <div key={grp.cycle} className="ax-cycle-block">
                  <div
                    className="ax-cycle-head"
                    role="button"
                    tabIndex={0}
                    onClick={() => setCollapsedCycles((prev) => ({ ...prev, [grp.cycle]: !prev[grp.cycle] }))}
                    onKeyDown={(e) => {
                      if (e.key === 'Enter') {
                        setCollapsedCycles((prev) => ({ ...prev, [grp.cycle]: !prev[grp.cycle] }));
                      }
                    }}
                  >
                    <div style={{ display: 'flex', alignItems: 'center', gap: 6 }}>
                      {isCollapsed ? <ChevronRight size={15} /> : <ChevronDown size={15} />}
                      <strong>
                        第 {grp.cycle + 1} 轮 ({grp.cycle}T)
                      </strong>
                      <span>
                        {grp.operableCount} 操作
                        {grp.passiveCount > 0 ? ` · ${grp.passiveCount} 非操作` : ''}
                      </span>
                    </div>
                    <span>到 {grp.endAv} AV</span>
                  </div>

                  {!isCollapsed &&
                    grp.buckets.map((bucket, bi) => {
                      const passiveOnly = bucket.operableCount === 0;
                      const hasUlt = bucket.rows.some((r) => isOperableAction(r) && isUltEvent(r));
                      return (
                        <React.Fragment key={`${grp.cycle}-${bucket.avKey}-${bi}`}>
                          {bucket.waveChange && (
                            <div className="ax-wave-banner">波次切换 · 进入第 {bucket.waveChange} 波</div>
                          )}
                          <div className={`ax-av-group ${passiveOnly ? 'is-passive-only' : ''}`}>
                            <div className={`ax-av-rail ${hasUlt ? 'is-has-ult' : ''}`}>
                              <span className="ax-av-num">{bucket.av.toFixed(1)}</span>
                              {bucket.operableCount > 1 && (
                                <span className="ax-av-sim">同动 {bucket.operableCount}</span>
                              )}
                            </div>

                            <div className="ax-av-cards">
                              {bucket.segments.map((seg) => {
                                if (seg.kind === 'operable') {
                                  const item = seg.item;
                                  const locked = canEditCurrentAxis && isActionLocked(item);
                                  const editable = canEditCurrentAxis && isOperableAction(item);
                                  const isSelected =
                                    selectedAction?.seq === item.seq &&
                                    (selectedRef?.side ?? currentSide) === sideKey;
                                  const skillType = resolveSkillType(item);
                                  const showType = shouldShowSkillTypeBadge(item.skill_name, skillType);
                                  const ultTiming = isUltEvent(item) ? displayedUltTimingMap.get(item.seq) : undefined;
                                  const ultCard = isUltEvent(item);
                                  const cardDraggable = Boolean(editable && ultCard && !locked && !simulating && backendOk && session.pre_battle_team.length > 0);
                                  const isDraggingThis = dragUltAction?.seq === item.seq;
                                  const dropOnThis = dropHint?.targetSeq === item.seq ? dropHint : null;
                                  const cardClasses = [
                                    'ax-act-card',
                                    'is-operable',
                                    isSelected ? 'is-selected' : '',
                                    item.is_ult ? 'is-ult' : '',
                                    item.is_aha ? 'is-aha' : '',
                                    item.is_enemy ? 'is-enemy' : '',
                                    locked ? 'is-locked' : '',
                                    cardDraggable ? 'is-draggable' : '',
                                    isDraggingThis ? 'is-dragging' : '',
                                  ]
                                    .filter(Boolean)
                                    .join(' ');

                                  return (
                                    <div
                                      key={`${sideKey}-${item.seq}`}
                                      className="ax-act-drop-wrap"
                                      onDragOver={(e) => {
                                        if (!dragUltAction || dragUltAction.seq === item.seq || !canEditCurrentAxis) return;
                                        e.preventDefault();
                                        e.dataTransfer.dropEffect = 'move';
                                        const rect = e.currentTarget.getBoundingClientRect();
                                        const pos: 'before' | 'after' = e.clientY - rect.top < rect.height / 2 ? 'before' : 'after';
                                        const label = buildDropLabel(item, pos);
                                        if (!dropHint || dropHint.targetSeq !== item.seq || dropHint.pos !== pos) {
                                          setDropHint({ targetSeq: item.seq, pos, label });
                                        }
                                      }}
                                      onDragLeave={(e) => {
                                        if (dropHint?.targetSeq === item.seq && !e.currentTarget.contains(e.relatedTarget as Node)) {
                                          setDropHint(null);
                                        }
                                      }}
                                      onDrop={(e) => {
                                        if (!dragUltAction || dragUltAction.seq === item.seq || !canEditCurrentAxis) return;
                                        e.preventDefault();
                                        const rect = e.currentTarget.getBoundingClientRect();
                                        const pos: 'before' | 'after' = e.clientY - rect.top < rect.height / 2 ? 'before' : 'after';
                                        handleDropUltCardOnTarget(item, pos);
                                      }}
                                    >
                                      {dropOnThis?.pos === 'before' && (
                                        <div className="ax-drop-line is-before">
                                          <span>{dropOnThis.label}</span>
                                        </div>
                                      )}
                                      <div
                                        draggable={cardDraggable}
                                        onDragStart={(e) => {
                                          if (!cardDraggable) return;
                                          setEditingSeq(null);
                                          setDragOrderActor(null);
                                          setDragUltAction(item);
                                          e.dataTransfer.effectAllowed = 'move';
                                          e.dataTransfer.setData('text/plain', String(item.seq));
                                        }}
                                        onDragEnd={() => {
                                          setDragUltAction(null);
                                          setDropHint(null);
                                        }}
                                        className={cardClasses}
                                        onClick={() => {
                                          setSelectedRef({ side: sideKey, seq: item.seq });
                                          if (editable) {
                                            setEditingSeq((prev) => (prev === item.seq ? null : item.seq));
                                          } else {
                                            setEditingSeq(null);
                                          }
                                        }}
                                      >
                                        <div className="ax-act-left">
                                          {cardDraggable && (
                                            <span
                                              className="ax-drag-handle"
                                              title="拖拽此终结技卡片调整施放顺序或前移/延后到某动前后"
                                              onClick={(e) => e.stopPropagation()}
                                            >
                                              <GripVertical size={14} />
                                            </span>
                                          )}
                                          <AvatarMedallion
                                            name={item.actor}
                                            element={charElementByName[item.actor]}
                                            size={36}
                                            square={item.is_enemy || item.is_aha}
                                            ultReady={item.is_ult}
                                          />
                                          <div className="ax-act-info">
                                            <div className="ax-act-title">
                                              <span>{displayActorName(item)}</span>
                                              <span className={`ax-badge ${item.is_ult ? 'is-warn' : ''}`}>
                                                {item.skill_name}
                                              </span>
                                              {showType && skillType && (
                                                <span className={`ax-skill-type is-${skillType.tone}`}>
                                                  {skillType.label}
                                                </span>
                                              )}
                                              {item.turn_index_for_actor && (
                                                <span style={{ fontSize: 11, color: 'var(--ax-ink-muted)' }}>
                                                  第 {item.turn_index_for_actor} 动
                                                </span>
                                              )}
                                              {item.ult_index_for_actor && (
                                                <span className="ax-ult-timing-pill is-compact">
                                                  {ultTiming ?? `第 ${item.ult_index_for_actor} 大`}
                                                </span>
                                              )}
                                            </div>
                                            <div className="ax-act-sub" style={{ alignItems: 'center' }}>
                                              <ActionTargetBadge item={item} teamNames={teamNames} />
                                              <span>#{item.seq}</span>
                                              {item.note && <span>· {item.note}</span>}
                                            </div>
                                          </div>
                                        </div>

                                        <div className="ax-act-right">
                                          {item.damage > 0 && (
                                            <span className="ax-act-dmg">{Math.round(item.damage).toLocaleString()}</span>
                                          )}
                                          {editable && (
                                            <button
                                              type="button"
                                              className={`ax-lock-btn ${locked ? 'is-locked' : ''}`}
                                              title={locked ? '已纳入 PlanLock 前缀锁' : '点击打开快捷操作与前缀锁'}
                                              onClick={(e) => {
                                                e.stopPropagation();
                                                setSelectedRef({ side: sideKey, seq: item.seq });
                                                setEditingSeq((prev) => (prev === item.seq ? null : item.seq));
                                              }}
                                            >
                                              {locked ? <Lock size={13} /> : <Unlock size={13} />}
                                            </button>
                                          )}
                                        </div>
                                      </div>
                                      {dropOnThis?.pos === 'after' && (
                                        <div className="ax-drop-line is-after">
                                          <span>{dropOnThis.label}</span>
                                        </div>
                                      )}

                                      {editingSeq === item.seq && editable && (
                                        <QuickActionPopover
                                          action={item}
                                          plan={resolvedEditPlan}
                                          teamNames={teamNames}
                                          enemyNames={enemyNames}
                                          busy={simulating}
                                          onApplyPlan={(nextPlan) => {
                                            setEditingSeq(null);
                                            setNewAxisAdopted(true);
                                            setSelectedRef(null);
                                            void simulateWithPlan(nextPlan);
                                          }}
                                          onLockHere={(nextLock) => {
                                            if (currentSide === 'new') {
                                              setNewAxisAdopted(true);
                                              void simulateWithPlan({ ...resolvedEditPlan, lock: nextLock });
                                            } else {
                                              void applyPlanLock(nextLock);
                                            }
                                          }}
                                          onClose={() => setEditingSeq(null)}
                                        />
                                      )}
                                    </div>
                                  );
                                }

                                return (
                                  <div key={seg.key} className="ax-passive-cluster">
                                    {seg.groups.map((pg) => {
                                      const lead = pg.lead;
                                      const dotTone = lead.is_aha
                                        ? 'aha'
                                        : lead.is_enemy || lead.side === 'enemy'
                                          ? 'enemy'
                                          : lead.side === 'system'
                                            ? 'system'
                                            : 'followup';
                                      const isSelected =
                                        (selectedRef?.side ?? currentSide) === sideKey &&
                                        pg.items.some((x) => x.seq === selectedAction?.seq);
                                      const skillType = resolveSkillType(lead);
                                      const showType = shouldShowSkillTypeBadge(lead.skill_name, skillType);
                                      const lastSeq = pg.items[pg.items.length - 1].seq;
                                      const pTgt = formatActionTarget(lead, teamNames);
                                      const showPTgt = lead.targets.length > 0 || pTgt.isAoE || pTgt.scope === 'self';
                                      return (
                                        <div
                                          key={`${sideKey}-${lead.seq}`}
                                          className={[
                                            'ax-passive-row',
                                            `is-${dotTone}`,
                                            isSelected ? 'is-selected' : '',
                                          ]
                                            .filter(Boolean)
                                            .join(' ')}
                                          onClick={() => {
                                            setEditingSeq(null);
                                            setSelectedRef({ side: sideKey, seq: lead.seq });
                                          }}
                                        >
                                          <div className="ax-passive-left">
                                            <span className={`ax-passive-dot is-${dotTone}`} />
                                            {showType && skillType && (
                                              <span className={`ax-skill-type is-compact is-${skillType.tone}`}>
                                                {skillType.label}
                                              </span>
                                            )}
                                            <span className="ax-passive-actor">{displayActorName(lead)}</span>
                                            <span className="ax-passive-skill">{lead.skill_name}</span>
                                            {showPTgt && (
                                              <span className="ax-passive-target" title={pTgt.tooltip}>
                                                → {pTgt.badgeText}
                                              </span>
                                            )}
                                            {pg.count > 1 && (
                                              <span className="ax-passive-count">×{pg.count}</span>
                                            )}
                                            <span className="ax-passive-seq">
                                              #{lead.seq}
                                              {pg.count > 1 ? `–#${lastSeq}` : ''}
                                            </span>
                                          </div>
                                          {lead.damage > 0 && (
                                            <span className="ax-passive-dmg">
                                              {Math.round(lead.damage).toLocaleString()}
                                            </span>
                                          )}
                                        </div>
                                      );
                                    })}
                                  </div>
                                );
                              })}
                            </div>
                          </div>
                        </React.Fragment>
                      );
                    })}
                </div>
              );
            })
          )}
        </section>

        {/* 右栏极简双页签（战斗日志 | 战场状态） */}
        <ActionInspectorPanel
          action={selectedAction}
          timeline={displayedTimeline}
          plan={resolvedEditPlan}
          characters={session.characters}
          enemyNames={enemyNames}
          damageByOwner={displayedDamageByOwner}
          damageByType={displayedDamageByType}
          ultTimingLabel={
            selectedAction && isUltEvent(selectedAction)
              ? ultTimingBySide[selectedRef?.side ?? currentSide].get(selectedAction.seq)
              : undefined
          }
          canEdit={canEditCurrentAxis}
          canManualJump={Boolean(session.pre_battle_team.length && currentSide === 'active')}
          manualJumpHint={
            currentSide === 'old'
              ? '「老轴」为只读快照，请切回「新轴」并采纳后再从此处手操'
              : currentSide === 'new'
                ? '请先点击上方「采纳新轴」后再从此步切入手操'
                : undefined
          }
          simulating={simulating}
          backendOk={backendOk}
          hasPreBattleTeam={session.pre_battle_team.length > 0}
          tab={inspectorTab}
          onTabChange={setInspectorTab}
          onApplyPlan={(nextPlan) => applyEditedPlan(nextPlan)}
          onLockHere={(nextLock) => {
            if (currentSide === 'new') {
              setNewAxisAdopted(true);
              void simulateWithPlan({ ...resolvedEditPlan, lock: nextLock });
            } else {
              void applyPlanLock(nextLock);
            }
          }}
          onJumpToManual={(seq) => void jumpToManualFromAction(seq)}
          onRecalculateVm={() => void simulateWithPlan(resolvedEditPlan)}
        />
      </div>

      <OptimizerDrawer
        open={optimizerOpen}
        onClose={() => setOptimizerOpen(false)}
        onDoneSwitchToDiff={() => {
          setInspectorTab('log');
          setAxisTab('new');
          setSelectedRef(null);
        }}
      />

      <SensitivityModal
        open={sensitivityOpen}
        report={sensitivityReport ?? optimizeResult?.sensitivity ?? null}
        busy={sensitivityBusy}
        onClose={() => setSensitivityOpen(false)}
      />

      <OptimizeDiffModal
        open={diffModalOpen}
        result={optimizeResult}
        originalMeta={oldAxisMeta}
        originalSourceLabel={oldAxisSourceLabel}
        charElementByName={charElementByName}
        adopted={newAxisAdopted}
        onClose={() => setDiffModalOpen(false)}
        onViewOld={() => {
          setEditingSeq(null);
          setAxisTab('old');
          setSelectedRef(null);
          setDiffModalOpen(false);
        }}
        onViewNew={() => {
          setEditingSeq(null);
          setAxisTab('new');
          setSelectedRef(null);
          setDiffModalOpen(false);
        }}
        onAdopt={() => {
          setEditingSeq(null);
          setAxisTab('new');
          setNewAxisAdopted(true);
          setSelectedRef(null);
          setDiffModalOpen(false);
          void adoptOptimizedPlan();
        }}
      />
    </div>
  );
};
