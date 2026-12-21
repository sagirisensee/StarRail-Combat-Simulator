import React, { useEffect, useMemo, useState } from 'react';
import {
  BarChart3,
  BookmarkPlus,
  ChevronDown,
  ChevronRight,
  Download,
  Eye,
  Flag,
  Play,
  RotateCcw,
  Sparkles,
  Target,
  Trash2,
  X,
} from 'lucide-react';
import { AvatarMedallion } from '../components/AvatarMedallion';
import { DamageOverviewCard, MEMBER_SLOT_COLORS } from '../components/DamageOverviewCard';
import { fetchCatalog, simulateSandboxOnServer } from '../lib/api';
import { downloadTextFile } from '../lib/exporters';
import { useWorkspace } from '../state/workspace';
import type {
  CatalogLightCone,
  CatalogRelicSet,
  RotationPlan,
  SandboxSimulateResponse,
  SavedSandboxRun,
  SavedSandboxTimelineStep,
} from '../types';

const STORAGE_KEY = 'astral_axis_sandbox_runs_v1';

type ChartMetric = 'total_damage' | 'dpav100' | 'damage_in_150av';
type ChartMode = 'total' | 'stacked';

interface EditableMember {
  uid: number;
  name: string;
  element: string;
  path: string;
  level: number;
  promotion: number;
  eidolon: number;
  enhanced: boolean;
  orig_light_cone_id: number;
  orig_light_cone_level: number;
  orig_light_cone_promotion: number;
  light_cone_id: number;
  light_cone_level: number;
  light_cone_promotion: number;
  light_cone_rank: number;
  cavern_set_1: number;
  cavern_set_2: number; // 0 => 4pc of cavern_set_1; >0 => 2pc + 2pc
  planar_set: number;
  policy: string;
  skill_tree: Record<string, unknown>;
  initial_sp: number | null;
  panel_stats: Record<string, number>;
  orig_panel_stats: Record<string, number>;
  orig_eidolon: number;
  orig_light_cone_rank: number;
  orig_cavern_1: number;
  orig_cavern_2: number;
  orig_planar: number;
}

const STAT_FIELDS: Array<{
  key: string;
  label: string;
  isPct: boolean;
  step: number;
}> = [
  { key: 'Speed', label: '速度', isPct: false, step: 1 },
  { key: 'Attack', label: '攻击力', isPct: false, step: 50 },
  { key: 'MaxHP', label: '生命值', isPct: false, step: 100 },
  { key: 'Defence', label: '防御力', isPct: false, step: 30 },
  { key: 'CriticalChance', label: '暴击率 %', isPct: true, step: 1 },
  { key: 'CriticalDamage', label: '暴击伤害 %', isPct: true, step: 5 },
  { key: 'BreakDamageAddedRatio', label: '击破特攻 %', isPct: true, step: 5 },
  { key: 'ElationDamageAddedRatio', label: '欢愉度 %', isPct: true, step: 5 },
  { key: 'SPRatio', label: '充能效率 %', isPct: true, step: 1 },
  { key: 'StatusProbability', label: '效果命中 %', isPct: true, step: 5 },
];

function num(v: unknown, fallback = 0): number {
  const n = Number(v);
  return Number.isFinite(n) ? n : fallback;
}

function buildEditableMembers(
  preBattleTeam: Record<string, unknown>[],
  cards: Array<{ uid: number; name: string; element: string; path: string }>,
): EditableMember[] {
  return preBattleTeam.map((raw, idx) => {
    const uid = num(raw.uid, idx + 1);
    const card = cards.find((c) => c.uid === uid) ?? cards[idx];
    const rsets = Array.isArray(raw.relic_sets)
      ? (raw.relic_sets as Array<{ set_id?: number; require_num?: number; count?: number }>)
      : [];
    const caverns = rsets.filter((r) => num(r.set_id) > 0 && num(r.set_id) < 300);
    const planars = rsets.filter((r) => num(r.set_id) >= 300);

    const uniqueCavern: Array<{ id: number; cnt: number }> = [];
    for (const r of caverns) {
      const id = num(r.set_id);
      const cnt = num(r.require_num ?? r.count, 2);
      const existing = uniqueCavern.find((u) => u.id === id);
      if (existing) existing.cnt = Math.max(existing.cnt, cnt);
      else uniqueCavern.push({ id, cnt });
    }
    const c1 = uniqueCavern[0]?.id ?? 0;
    const c2 =
      uniqueCavern.length > 1
        ? uniqueCavern[1].id
        : uniqueCavern[0]?.cnt === 2
          ? 0
          : 0;
    const p1 = planars[0] ? num(planars[0].set_id) : 0;

    const rawPanel =
      raw.panel_stats && typeof raw.panel_stats === 'object'
        ? (raw.panel_stats as Record<string, unknown>)
        : {};
    const panel: Record<string, number> = {};
    for (const [k, v] of Object.entries(rawPanel)) {
      const n = Number(v);
      if (Number.isFinite(n)) panel[k] = n;
    }
    if (!panel.MaxHP) panel.MaxHP = num(raw.max_hp, 3000);
    if (!panel.Attack) panel.Attack = num(raw.attack, 1500);
    if (!panel.Defence) panel.Defence = num(raw.defence, 900);
    if (!panel.Speed) panel.Speed = num(raw.speed, 100);
    if (!panel.CriticalChance && raw.crit_rate !== undefined) panel.CriticalChance = num(raw.crit_rate);
    if (!panel.CriticalDamage && raw.crit_dmg !== undefined) panel.CriticalDamage = num(raw.crit_dmg);
    if (!panel.BreakDamageAddedRatio && raw.break_effect !== undefined) panel.BreakDamageAddedRatio = num(raw.break_effect);
    if (!panel.SPRatio && raw.energy_regen_rate !== undefined) panel.SPRatio = num(raw.energy_regen_rate);
    if (!panel.StatusProbability && raw.effect_hit_rate !== undefined) panel.StatusProbability = num(raw.effect_hit_rate);
    if (!panel.ElationDamageAddedRatio && raw.elation !== undefined) panel.ElationDamageAddedRatio = num(raw.elation);

    const lcId = num(raw.light_cone_id, 0);
    const lcLv = num(raw.light_cone_level, 80);
    const lcPro = num(raw.light_cone_promotion, 6);
    const lcRank = num(raw.light_cone_rank, 1);
    const eido = num(raw.rank, 0);

    return {
      uid,
      name: String(raw.name || card?.name || `UID_${uid}`),
      element: card?.element || 'Physical',
      path: card?.path || 'Destruction',
      level: num(raw.level, 80),
      promotion: num(raw.promotion, 6),
      eidolon: eido,
      enhanced: num(raw.enhanced_id, 0) > 0,
      orig_light_cone_id: lcId,
      orig_light_cone_level: lcLv,
      orig_light_cone_promotion: lcPro,
      light_cone_id: lcId,
      light_cone_level: lcLv,
      light_cone_promotion: lcPro,
      light_cone_rank: lcRank,
      cavern_set_1: c1,
      cavern_set_2: c2,
      planar_set: p1,
      policy: 'E',
      skill_tree:
        raw.skill_tree && typeof raw.skill_tree === 'object'
          ? (raw.skill_tree as Record<string, unknown>)
          : {},
      initial_sp: raw.initial_sp !== undefined && raw.initial_sp !== null ? num(raw.initial_sp) : null,
      panel_stats: { ...panel },
      orig_panel_stats: { ...panel },
      orig_eidolon: eido,
      orig_light_cone_rank: lcRank,
      orig_cavern_1: c1,
      orig_cavern_2: c2,
      orig_planar: p1,
    };
  });
}

function loadSavedRuns(): SavedSandboxRun[] {
  try {
    const raw = localStorage.getItem(STORAGE_KEY);
    if (!raw) return [];
    const arr = JSON.parse(raw);
    return Array.isArray(arr) ? (arr as SavedSandboxRun[]) : [];
  } catch {
    return [];
  }
}

export const SandboxPage: React.FC = () => {
  const {
    backendOk,
    apiBaseUrl,
    samples,
    savedTeams,
    activeTeamId,
    selectSavedTeam,
    session,
    loadSampleLog,
    navigate,
  } = useWorkspace();

  const [enemyCount, setEnemyCount] = useState<1 | 3 | 5>(1);
  const [enemyLevel, setEnemyLevel] = useState(95);
  const [avBudget, setAvBudget] = useState(300);
  const [weaknessMatch, setWeaknessMatch] = useState(true);
  const [alwaysBroken, setAlwaysBroken] = useState(true);
  const [enemyResPct, setEnemyResPct] = useState(0);
  const [enemyToughness, setEnemyToughness] = useState(100);
  const [critMode, setCritMode] = useState<'expected' | 'always' | 'never'>('expected');

  const [lightCones, setLightCones] = useState<CatalogLightCone[]>([]);
  const [relicSets, setRelicSets] = useState<CatalogRelicSet[]>([]);
  const [lcFilter, setLcFilter] = useState('');

  const [members, setMembers] = useState<EditableMember[]>([]);
  const [selectedIdx, setSelectedIdx] = useState(0);
  const [running, setRunning] = useState(false);
  const [runningOpt, setRunningOpt] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [lastResult, setLastResult] = useState<SandboxSimulateResponse | null>(null);
  const [showTimeline, setShowTimeline] = useState(false);
  const [saveLabelDraft, setSaveLabelDraft] = useState('');

  const [savedRuns, setSavedRuns] = useState<SavedSandboxRun[]>(() => loadSavedRuns());
  const [baselineRunId, setBaselineRunId] = useState<string | null>(null);
  const [hiddenRunIds, setHiddenRunIds] = useState<Record<string, boolean>>({});
  const [chartMetric, setChartMetric] = useState<ChartMetric>('total_damage');
  const [chartMode, setChartMode] = useState<ChartMode>('total');
  const [sortByValue, setSortByValue] = useState(true);
  const [viewingRun, setViewingRun] = useState<{ label: string; timeline: SavedSandboxTimelineStep[]; totalDamage: number; avBudget: number; policies: Record<string, string> } | null>(null);

  useEffect(() => {
    try {
      localStorage.setItem(STORAGE_KEY, JSON.stringify(savedRuns));
    } catch {
      // ignore storage quota errors
    }
  }, [savedRuns]);

  useEffect(() => {
    if (!backendOk) return;
    fetchCatalog(apiBaseUrl)
      .then((cat) => {
        setLightCones(cat.light_cones ?? []);
        setRelicSets(cat.relic_sets ?? []);
      })
      .catch(() => {
        // non-fatal
      });
  }, [apiBaseUrl, backendOk]);

  // Sync members when a new session is loaded
  useEffect(() => {
    if (!session || !session.pre_battle_team.length) return;
    setMembers(buildEditableMembers(session.pre_battle_team, session.characters));
    setSelectedIdx(0);
    setLastResult(null);
  }, [session]);

  const lcNameMap = useMemo(() => {
    const m = new Map<number, CatalogLightCone>();
    for (const lc of lightCones) m.set(lc.id, lc);
    return m;
  }, [lightCones]);

  const relicNameMap = useMemo(() => {
    const m = new Map<number, CatalogRelicSet>();
    for (const rs of relicSets) m.set(rs.id, rs);
    return m;
  }, [relicSets]);

  const cavernSets = useMemo(() => relicSets.filter((r) => !r.is_planar), [relicSets]);
  const planarSets = useMemo(() => relicSets.filter((r) => r.is_planar), [relicSets]);

  const selectedMember = members[selectedIdx] ?? null;

  const filteredLightCones = useMemo(() => {
    const q = lcFilter.trim().toLowerCase();
    return lightCones
      .filter((lc) => {
        if (!q) return true;
        return lc.name.toLowerCase().includes(q) || String(lc.id).includes(q) || lc.path_cn.includes(q);
      })
      .slice(0, 180);
  }, [lcFilter, lightCones]);

  const updateMember = (idx: number, patch: Partial<EditableMember>) => {
    setMembers((prev) => prev.map((m, i) => (i === idx ? { ...m, ...patch } : m)));
  };

  const updateMemberStat = (idx: number, key: string, value: number) => {
    setMembers((prev) =>
      prev.map((m, i) =>
        i === idx ? { ...m, panel_stats: { ...m.panel_stats, [key]: value } } : m,
      ),
    );
  };

  const resetMemberToOrig = (idx: number) => {
    setMembers((prev) =>
      prev.map((m, i) =>
        i === idx
          ? {
              ...m,
              eidolon: m.orig_eidolon,
              light_cone_id: m.orig_light_cone_id,
              light_cone_rank: m.orig_light_cone_rank,
              cavern_set_1: m.orig_cavern_1,
              cavern_set_2: m.orig_cavern_2,
              planar_set: m.orig_planar,
              panel_stats: { ...m.orig_panel_stats },
            }
          : m,
      ),
    );
  };

  const buildConditionSummary = (): string => {
    const diffs: string[] = [];
    for (const m of members) {
      const parts: string[] = [];
      if (m.eidolon !== m.orig_eidolon) parts.push(`E${m.eidolon}`);
      if (m.light_cone_id !== m.orig_light_cone_id) {
        const lcn = lcNameMap.get(m.light_cone_id)?.name ?? `光锥${m.light_cone_id}`;
        parts.push(`${lcn}S${m.light_cone_rank}`);
      } else if (m.light_cone_rank !== m.orig_light_cone_rank) {
        parts.push(`S${m.light_cone_rank}`);
      }
      if (m.cavern_set_1 !== m.orig_cavern_1 || m.cavern_set_2 !== m.orig_cavern_2) {
        const n1 = relicNameMap.get(m.cavern_set_1)?.name ?? `${m.cavern_set_1}`;
        parts.push(m.cavern_set_2 > 0 ? `${n1}2+散2` : `${n1}4`);
      }
      if (m.planar_set !== m.orig_planar && m.planar_set > 0) {
        const np = relicNameMap.get(m.planar_set)?.name ?? `${m.planar_set}`;
        parts.push(`${np}2`);
      }
      const dspd = (m.panel_stats.Speed ?? 0) - (m.orig_panel_stats.Speed ?? 0);
      if (Math.abs(dspd) >= 0.5) parts.push(`速${dspd > 0 ? `+${dspd.toFixed(0)}` : dspd.toFixed(0)}`);
      if (parts.length > 0) diffs.push(`${m.name}(${parts.join('·')})`);
    }
    const condTags = [`${enemyLevel}级${enemyCount}敌`, `${avBudget}AV`];
    if (weaknessMatch) condTags.push('全弱点');
    if ((weaknessMatch ? 0 : enemyResPct) === 0) condTags.push('无抗性');
    if (alwaysBroken) condTags.push('全程破韧');
    const base = condTags.join('·');
    return diffs.length > 0 ? `${base} · ${diffs.join(' ')}` : `${base} · 默认基准配置`;
  };

  const runSandbox = async (optimize: boolean) => {
    if (!members.length) {
      setError('请先导入战斗日志或从右侧选择一支仓库样本队伍。');
      return;
    }
    if (!backendOk) {
      setError('木桩测试需要连接本地 Rust 引擎服务（hsr serve）。');
      return;
    }
    setError(null);
    if (optimize) setRunningOpt(true);
    else setRunning(true);
    try {
      const preBattleTeam = members.map((m) => {
        const relicSetsPayload: Array<{ set_id: number; require_num: number }> = [];
        if (m.cavern_set_1 > 0) {
          if (m.cavern_set_2 > 0 && m.cavern_set_2 !== m.cavern_set_1) {
            relicSetsPayload.push({ set_id: m.cavern_set_1, require_num: 2 });
            relicSetsPayload.push({ set_id: m.cavern_set_2, require_num: 2 });
          } else {
            relicSetsPayload.push({ set_id: m.cavern_set_1, require_num: 2 });
            relicSetsPayload.push({ set_id: m.cavern_set_1, require_num: 4 });
          }
        }
        if (m.planar_set > 0) {
          relicSetsPayload.push({ set_id: m.planar_set, require_num: 2 });
        }
        return {
          uid: m.uid,
          name: m.name,
          level: m.level,
          promotion: m.promotion,
          rank: m.eidolon,
          enhanced_id: m.enhanced ? 1 : 0,
          orig_light_cone_id: m.orig_light_cone_id,
          orig_light_cone_level: m.orig_light_cone_level,
          orig_light_cone_promotion: m.orig_light_cone_promotion,
          light_cone_id: m.light_cone_id,
          light_cone_level: m.light_cone_level,
          light_cone_promotion: m.light_cone_promotion,
          light_cone_rank: m.light_cone_rank,
          initial_sp: m.initial_sp,
          panel_stats: m.panel_stats,
          skill_tree: m.skill_tree,
          relic_sets: relicSetsPayload,
        };
      });

      const plan: RotationPlan = {
        aim: 'boss',
        members: members.map((m) => ({
          member: m.name,
          rotation: m.policy,
        })),
      };

      const resp = await simulateSandboxOnServer(apiBaseUrl, {
        stage_id: session?.meta.stage_id || 30127121,
        enemy_count: enemyCount,
        enemy_level: enemyLevel,
        weakness_match: weaknessMatch,
        enemy_res: weaknessMatch ? 0 : enemyResPct / 100,
        enemy_toughness: enemyToughness,
        always_broken: alwaysBroken,
        ignore_elation_debt: true,
        av_budget: avBudget,
        crit_mode: critMode,
        optimize,
        pre_battle_team: preBattleTeam,
        technique_users: members.map((m) => m.name),
        plan,
      });
      setLastResult(resp);
      setSaveLabelDraft(buildConditionSummary() + (optimize ? ' [自动最优]' : ''));
    } catch (err) {
      setError((err as Error).message || '木桩模拟失败');
    } finally {
      setRunning(false);
      setRunningOpt(false);
    }
  };

  const compactTimelineSteps = (tl: SandboxSimulateResponse['timeline']): SavedSandboxTimelineStep[] =>
    tl.map((ev) => ({
      seq: ev.seq,
      av: ev.av,
      cycle: ev.cycle,
      wave: ev.wave,
      actor: ev.actor,
      action_type: ev.action_type,
      skill_name: ev.skill_name,
      targets: ev.targets ?? [],
      damage: ev.damage,
      sp_after: ev.sp_after,
    }));

  const exportAxis = (
    fmt: 'md' | 'json' | 'csv',
    label: string,
    timeline: SavedSandboxTimelineStep[],
    meta: { totalDamage: number; avBudget: number; policies?: Record<string, string> },
  ) => {
    const safeName = label.replace(/[\\/:*?"<>|]/g, '_').slice(0, 48) || 'sandbox_axis';
    if (fmt === 'json') {
      downloadTextFile(
        `${safeName}.json`,
        JSON.stringify({ label, ...meta, timeline }, null, 2),
        'application/json;charset=utf-8',
      );
      return;
    }
    if (fmt === 'csv') {
      const header = '序号,AV,轮次,波次,角色,动作类型,技能,目标,伤害,剩余SP';
      const rows = timeline.map((ev) =>
        [
          ev.seq,
          ev.av.toFixed(2),
          ev.cycle,
          ev.wave,
          `"${ev.actor.replace(/"/g, '""')}"`,
          ev.action_type,
          `"${ev.skill_name.replace(/"/g, '""')}"`,
          `"${(ev.targets ?? []).join('/').replace(/"/g, '""')}"`,
          Math.round(ev.damage),
          ev.sp_after ?? '',
        ].join(','),
      );
      downloadTextFile(`${safeName}.csv`, [header, ...rows].join('\n'), 'text/csv;charset=utf-8');
      return;
    }
    const polStr = meta.policies
      ? Object.entries(meta.policies)
          .map(([k, v]) => `${k}=${v}`)
          .join(' | ')
      : '';
    const lines = [
      `# ${label}`,
      '',
      `- 总伤害：\`${Math.round(meta.totalDamage).toLocaleString()}\``,
      `- 轴长：\`${meta.avBudget} AV\``,
      ...(polStr ? [`- 策略：\`${polStr}\``] : []),
      '',
      '| # | AV | 轮 | 角色 | 动作 | 技能 | 目标 | 伤害 | SP |',
      '| :-: | :-: | :-: | :--- | :---: | :--- | :--- | ---: | :-: |',
      ...timeline.map(
        (ev) =>
          `| ${ev.seq} | ${ev.av.toFixed(1)} | ${ev.cycle} | ${ev.actor} | ${ev.action_type} | ${ev.skill_name} | ${(ev.targets ?? []).join('/')} | ${ev.damage > 0 ? Math.round(ev.damage).toLocaleString() : '—'} | ${ev.sp_after ?? '—'} |`,
      ),
    ];
    downloadTextFile(`${safeName}.md`, lines.join('\n'), 'text/markdown;charset=utf-8');
  };

  const handleSaveCurrentRun = () => {
    if (!lastResult) return;
    const finalAv = Math.max(1e-4, lastResult.meta.final_av || avBudget);
    const run: SavedSandboxRun = {
      id: `${Date.now()}-${Math.random().toString(36).slice(2, 6)}`,
      label: saveLabelDraft.trim() || buildConditionSummary(),
      created_at: Date.now(),
      enemy_count: enemyCount,
      enemy_level: enemyLevel,
      av_budget: avBudget,
      weakness_match: weaknessMatch,
      always_broken: alwaysBroken,
      crit_mode: critMode,
      optimized: Boolean(lastResult.sandbox?.optimized),
      total_damage: lastResult.meta.total_damage,
      dpav100: (lastResult.meta.total_damage / finalAv) * 100,
      damage_in_150av: lastResult.meta.damage_in_150av ?? 0,
      peak_150av_damage: lastResult.meta.peak_150av_damage?.damage ?? 0,
      peak_150av_range: lastResult.meta.peak_150av_damage
        ? `${lastResult.meta.peak_150av_damage.start_av.toFixed(1)}–${lastResult.meta.peak_150av_damage.end_av.toFixed(1)} AV`
        : '',
      damage_by_owner: { ...lastResult.damage_by_owner },
      hits_by_owner: { ...(lastResult.hits_by_owner ?? {}) },
      damage_by_type: { ...lastResult.damage_by_type },
      best_policies: { ...(lastResult.sandbox?.best_policies ?? {}) },
      timeline: compactTimelineSteps(lastResult.timeline),
    };
    setSavedRuns((prev) => {
      const next = [...prev, run];
      if (!baselineRunId && next.length === 1) setBaselineRunId(run.id);
      return next;
    });
  };

  const updateRunLabel = (id: string, label: string) => {
    setSavedRuns((prev) => prev.map((r) => (r.id === id ? { ...r, label } : r)));
  };

  const deleteRun = (id: string) => {
    setSavedRuns((prev) => prev.filter((r) => r.id !== id));
    if (baselineRunId === id) setBaselineRunId(null);
  };

  const exportSavedRuns = (fmt: 'json' | 'csv') => {
    if (!savedRuns.length) return;
    if (fmt === 'json') {
      downloadTextFile(
        'astral_axis_sandbox_compare.json',
        JSON.stringify(savedRuns, null, 2),
        'application/json;charset=utf-8',
      );
      return;
    }
    const header = ['标注条件', '敌人数', '等级', 'AV', '全弱点', '全程破韧', '自动最优', '总伤害', '每100AV', '150AV内伤害', '最高150AV爆发'].join(',');
    const lines = savedRuns.map((r) =>
      [
        `"${r.label.replace(/"/g, '""')}"`,
        r.enemy_count,
        r.enemy_level,
        r.av_budget,
        r.weakness_match ? '是' : '否',
        r.always_broken !== false ? '是' : '否',
        r.optimized ? '是' : '否',
        Math.round(r.total_damage),
        Math.round(r.dpav100),
        Math.round(r.damage_in_150av),
        Math.round(r.peak_150av_damage),
      ].join(','),
    );
    downloadTextFile('astral_axis_sandbox_compare.csv', [header, ...lines].join('\n'), 'text/csv;charset=utf-8');
  };

  const visibleRuns = useMemo(() => {
    const arr = savedRuns.filter((r) => !hiddenRunIds[r.id]);
    if (sortByValue) {
      return [...arr].sort((a, b) => b[chartMetric] - a[chartMetric]);
    }
    return arr;
  }, [chartMetric, hiddenRunIds, savedRuns, sortByValue]);

  const maxChartVal = useMemo(
    () => Math.max(1, ...visibleRuns.map((r) => r[chartMetric])),
    [chartMetric, visibleRuns],
  );

  const baselineRun = useMemo(
    () => savedRuns.find((r) => r.id === baselineRunId) ?? visibleRuns[0] ?? null,
    [baselineRunId, savedRuns, visibleRuns],
  );

  const allOwnerNames = useMemo(() => {
    const set = new Set<string>(members.map((m) => m.name));
    for (const r of visibleRuns) {
      for (const k of Object.keys(r.damage_by_owner)) set.add(k);
    }
    return Array.from(set);
  }, [members, visibleRuns]);

  const dummySlots = useMemo(() => {
    if (enemyCount === 1) return [{ label: '主', center: true }];
    if (enemyCount === 3) return [{ label: '左', center: false }, { label: '主', center: true }, { label: '右', center: false }];
    return [
      { label: '1', center: false },
      { label: '2', center: false },
      { label: '主', center: true },
      { label: '4', center: false },
      { label: '5', center: false },
    ];
  }, [enemyCount]);

  return (
    <div className="ax-sb-page">
      {/* 顶部标题与队伍载入栏 */}
      <section className="ax-sb-hero">
        <div className="ax-sb-hero-title">
          <h1>
            <Target size={20} color="var(--ax-rose)" />
            木桩沙盒 · 伤害对比测试
            <span className="ax-badge is-brand">无交互 · 全程破韧 · 不计欢愉负债</span>
          </h1>
          <p>
            默认标准：300 行动值 · 95 级单体敌人 · 全弱点 · 无抗性 · 无交互 · 全程破韧 · 不计欢愉负债。可随时切换 1/3/5 敌、调整星魂/光锥/遗器并保存条状对比图。
          </p>
        </div>

        <div style={{ display: 'flex', flexWrap: 'wrap', gap: 8, alignItems: 'center' }}>
          {savedTeams.length > 0 && (
            <select
              className="ax-input"
              style={{ maxWidth: 240, padding: '6px 9px', fontSize: 12.5 }}
              value={activeTeamId ?? ''}
              onChange={(e) => {
                if (e.target.value) selectSavedTeam(e.target.value);
              }}
            >
              <option value="">切换已保存队伍…</option>
              {savedTeams.map((t) => (
                <option key={t.id} value={t.id}>
                  {t.name}
                </option>
              ))}
            </select>
          )}
          {samples.length > 0 && (
            <select
              className="ax-input"
              style={{ maxWidth: 220, padding: '6px 9px', fontSize: 12.5 }}
              defaultValue=""
              onChange={(e) => {
                if (e.target.value) void loadSampleLog(e.target.value);
              }}
            >
              <option value="">从样本添加队伍…</option>
              {samples.slice(0, 40).map((s) => (
                <option key={s.filename} value={s.filename}>
                  {s.team_names.length ? s.team_names.join('/') : s.filename} (#{s.stage_id})
                </option>
              ))}
            </select>
          )}
          <button type="button" className="ax-btn is-sm" onClick={() => navigate('upload')}>
            管理队伍 / 导入
          </button>
        </div>
      </section>

      {error && (
        <div
          className="ax-card"
          style={{
            padding: '10px 14px',
            borderColor: 'var(--ax-danger)',
            background: 'var(--ax-danger-soft)',
            color: 'var(--ax-danger)',
            fontSize: 13,
            fontWeight: 600,
          }}
        >
          {error}
        </div>
      )}

      {/* 主编辑区：左配置 + 右实时伤害 */}
      <div className="ax-sb-grid">
        <div style={{ display: 'flex', flexDirection: 'column', gap: 14 }}>
          {/* 1. 木桩敌人配置 */}
          <section className="ax-sb-panel">
            <div className="ax-sb-sec-title">
              <span>1. 木桩敌人设置（无交互 · 不计欢愉负债）</span>
              <span className="ax-badge">Lv.{enemyLevel} · {alwaysBroken ? '全程破韧' : '常规韧性'}</span>
            </div>

            <div className="ax-sb-enemy-pills">
              {([1, 3, 5] as const).map((cnt) => (
                <button
                  key={cnt}
                  type="button"
                  className={`ax-sb-enemy-btn ${enemyCount === cnt ? 'is-active' : ''}`}
                  onClick={() => setEnemyCount(cnt)}
                >
                  <strong>{cnt} 个敌人</strong>
                  <span>{cnt === 1 ? '对单木桩' : cnt === 3 ? '扩散/三人桩' : '对群五人桩'}</span>
                </button>
              ))}
            </div>

            <div className="ax-sb-formation" aria-label="敌方站位预览">
              {dummySlots.map((slot, i) => (
                <div
                  key={i}
                  className={`ax-sb-dummy-node ${slot.center ? 'is-center' : ''}`}
                >
                  <span>木桩{slot.label}</span>
                  <small>{alwaysBroken ? '∞ HP · 破韧' : '∞ HP'}</small>
                </div>
              ))}
            </div>

            <div className="ax-sb-field-grid">
              <label className="ax-sb-field">
                <span>测试轴长 (AV)</span>
                <input
                  type="number"
                  min={50}
                  max={600}
                  step={50}
                  value={avBudget}
                  onChange={(e) => setAvBudget(Math.max(50, Math.min(600, Number(e.target.value) || 300)))}
                />
              </label>
              <label className="ax-sb-field">
                <span>敌人等级</span>
                <input
                  type="number"
                  min={1}
                  max={120}
                  value={enemyLevel}
                  onChange={(e) => setEnemyLevel(Math.max(1, Math.min(120, Number(e.target.value) || 95)))}
                />
              </label>
              <label className="ax-sb-field">
                <span>韧性上限</span>
                <input
                  type="number"
                  min={0}
                  max={600}
                  step={10}
                  value={enemyToughness}
                  onChange={(e) => setEnemyToughness(Math.max(0, Number(e.target.value) || 0))}
                />
              </label>
              <label className="ax-sb-field">
                <span>暴击计算</span>
                <select
                  value={critMode}
                  onChange={(e) => setCritMode(e.target.value as 'expected' | 'always' | 'never')}
                >
                  <option value="expected">期望暴击</option>
                  <option value="always">必定暴击</option>
                  <option value="never">不暴击</option>
                </select>
              </label>
            </div>

            <div style={{ display: 'flex', flexWrap: 'wrap', alignItems: 'center', justifyContent: 'space-between', gap: 10, fontSize: 12.5 }}>
              <label style={{ display: 'inline-flex', alignItems: 'center', gap: 6, cursor: 'pointer', fontWeight: 600 }}>
                <input
                  type="checkbox"
                  checked={weaknessMatch}
                  onChange={(e) => setWeaknessMatch(e.target.checked)}
                />
                全弱点（7 属性 · 无抗性）
              </label>
              <label style={{ display: 'inline-flex', alignItems: 'center', gap: 6, cursor: 'pointer', fontWeight: 600 }}>
                <input
                  type="checkbox"
                  checked={alwaysBroken}
                  onChange={(e) => setAlwaysBroken(e.target.checked)}
                />
                全程破韧
              </label>
              {!weaknessMatch && (
                <label style={{ display: 'inline-flex', alignItems: 'center', gap: 4 }}>
                  <span>抗性%</span>
                  <input
                    type="number"
                    style={{ width: 58, padding: '2px 6px', borderRadius: 6, border: '1px solid var(--ax-line-strong)' }}
                    value={enemyResPct}
                    onChange={(e) => setEnemyResPct(Number(e.target.value) || 0)}
                  />
                </label>
              )}
            </div>
          </section>

          {/* 2. 角色星魂 / 光锥 / 遗器编辑器 */}
          <section className="ax-sb-panel">
            <div className="ax-sb-sec-title">
              <span>2. 调整配装（星魂 · 光锥 · 遗器）</span>
              {selectedMember && (
                <button
                  type="button"
                  className="ax-btn is-sm is-ghost"
                  onClick={() => resetMemberToOrig(selectedIdx)}
                >
                  <RotateCcw size={12} />
                  重置当前角色
                </button>
              )}
            </div>

            {!members.length ? (
              <div style={{ fontSize: 13, color: 'var(--ax-ink-muted)', padding: '12px 4px' }}>
                尚未载入队伍。请在上方选择一支仓库样本队伍，或前往「日志导入」上传 .jsonl 战斗日志。
              </div>
            ) : (
              <>
                <div className="ax-sb-member-tabs">
                  {members.map((m, idx) => (
                    <button
                      key={`${m.uid}-${idx}`}
                      type="button"
                      className={`ax-sb-member-tab ${selectedIdx === idx ? 'is-active' : ''}`}
                      onClick={() => setSelectedIdx(idx)}
                    >
                      <AvatarMedallion name={m.name} avatarId={m.uid} element={m.element} size={34} eidolon={m.eidolon} />
                      <div className="ax-sb-member-tab-info">
                        <strong>{m.name}</strong>
                        <span>
                          E{m.eidolon} · {lcNameMap.get(m.light_cone_id)?.name ?? `光锥${m.light_cone_id}`} S{m.light_cone_rank}
                        </span>
                      </div>
                    </button>
                  ))}
                </div>

                {selectedMember && (
                  <div style={{ display: 'flex', flexDirection: 'column', gap: 11, borderTop: '1px dashed var(--ax-line)', paddingTop: 10 }}>
                    {/* 星魂 */}
                    <div className="ax-sb-field">
                      <span>星魂等级（当前 E{selectedMember.eidolon}，原 E{selectedMember.orig_eidolon}）</span>
                      <div className="ax-sb-seg-row">
                        {[0, 1, 2, 3, 4, 5, 6].map((e) => (
                          <button
                            key={e}
                            type="button"
                            className={`ax-sb-seg-btn ${selectedMember.eidolon === e ? 'is-active' : ''}`}
                            onClick={() => updateMember(selectedIdx, { eidolon: e })}
                          >
                            E{e}
                          </button>
                        ))}
                      </div>
                    </div>

                    {/* 光锥 + 叠影 */}
                    <div className="ax-sb-field">
                      <span>光锥（切换时自动按官方白值差修正攻击/生命/防御）</span>
                      <input
                        type="text"
                        placeholder="搜索光锥名 / 命途 / ID…"
                        value={lcFilter}
                        onChange={(e) => setLcFilter(e.target.value)}
                      />
                      <select
                        value={selectedMember.light_cone_id}
                        onChange={(e) => updateMember(selectedIdx, { light_cone_id: Number(e.target.value) })}
                      >
                        {!filteredLightCones.some((lc) => lc.id === selectedMember.light_cone_id) &&
                          selectedMember.light_cone_id > 0 && (
                            <option value={selectedMember.light_cone_id}>
                              {lcNameMap.get(selectedMember.light_cone_id)?.name ?? `光锥 ${selectedMember.light_cone_id}`}
                            </option>
                          )}
                        {filteredLightCones.map((lc) => (
                          <option key={lc.id} value={lc.id}>
                            [{lc.rarity}★ {lc.path_cn}] {lc.name} ({lc.id})
                          </option>
                        ))}
                      </select>
                      <div className="ax-sb-seg-row" style={{ marginTop: 4 }}>
                        {[1, 2, 3, 4, 5].map((s) => (
                          <button
                            key={s}
                            type="button"
                            className={`ax-sb-seg-btn is-brand ${selectedMember.light_cone_rank === s ? 'is-active' : ''}`}
                            onClick={() => updateMember(selectedIdx, { light_cone_rank: s })}
                          >
                            叠{s}
                          </button>
                        ))}
                      </div>
                    </div>

                    {/* 遗器套装 */}
                    <div className="ax-sb-field-grid">
                      <label className="ax-sb-field">
                        <span>外圈套装 1</span>
                        <select
                          value={selectedMember.cavern_set_1}
                          onChange={(e) => updateMember(selectedIdx, { cavern_set_1: Number(e.target.value) })}
                        >
                          <option value={0}>无</option>
                          {cavernSets.map((rs) => (
                            <option key={rs.id} value={rs.id}>
                              {rs.name} ({rs.id})
                            </option>
                          ))}
                        </select>
                      </label>
                      <label className="ax-sb-field">
                        <span>外圈套装 2（留空为 4 件套）</span>
                        <select
                          value={selectedMember.cavern_set_2}
                          onChange={(e) => updateMember(selectedIdx, { cavern_set_2: Number(e.target.value) })}
                        >
                          <option value={0}>同套装 4 件套</option>
                          {cavernSets.map((rs) => (
                            <option key={rs.id} value={rs.id}>
                              +2件 {rs.name}
                            </option>
                          ))}
                        </select>
                      </label>
                    </div>

                    <div className="ax-sb-field-grid">
                      <label className="ax-sb-field">
                        <span>位面饰品 2 件套</span>
                        <select
                          value={selectedMember.planar_set}
                          onChange={(e) => updateMember(selectedIdx, { planar_set: Number(e.target.value) })}
                        >
                          <option value={0}>无</option>
                          {planarSets.map((rs) => (
                            <option key={rs.id} value={rs.id}>
                              {rs.name} ({rs.id})
                            </option>
                          ))}
                        </select>
                      </label>
                      <label className="ax-sb-field">
                        <span>默认循环</span>
                        <select
                          value={selectedMember.policy}
                          onChange={(e) => updateMember(selectedIdx, { policy: e.target.value })}
                        >
                          <option value="E">全程战技 (E)</option>
                          <option value="EA">EA</option>
                          <option value="EAA">EAA</option>
                          <option value="A">全程普攻 (A)</option>
                          <option value="S">智能辅助 (S)</option>
                        </select>
                      </label>
                    </div>

                    {/* 遗器词条 / 战前面板微调 */}
                    <div className="ax-sb-field">
                      <span>遗器词条 / 战前面板数值微调</span>
                      <div className="ax-sb-stat-grid">
                        {STAT_FIELDS.map((sf) => {
                          const rawVal = selectedMember.panel_stats[sf.key] ?? 0;
                          const displayVal = sf.isPct ? Number((rawVal * 100).toFixed(1)) : Number(rawVal.toFixed(1));
                          return (
                            <label key={sf.key} className="ax-sb-stat-input">
                              <span>{sf.label}</span>
                              <input
                                type="number"
                                step={sf.step}
                                value={displayVal}
                                onChange={(e) => {
                                  const v = Number(e.target.value);
                                  if (Number.isFinite(v)) {
                                    updateMemberStat(selectedIdx, sf.key, sf.isPct ? v / 100 : v);
                                  }
                                }}
                              />
                            </label>
                          );
                        })}
                      </div>
                    </div>
                  </div>
                )}
              </>
            )}

            <div style={{ display: 'flex', gap: 8, flexWrap: 'wrap', paddingTop: 4 }}>
              <button
                type="button"
                className="ax-btn is-primary"
                style={{ flex: 1 }}
                disabled={!backendOk || !members.length || running || runningOpt}
                onClick={() => void runSandbox(false)}
              >
                <Play size={15} />
                {running ? '模拟中…' : `运行 ${avBudget} AV 测试`}
              </button>
              <button
                type="button"
                className="ax-btn is-brand"
                disabled={!backendOk || !members.length || running || runningOpt}
                onClick={() => void runSandbox(true)}
                title="使用多核 Grid + Beam Search 在木桩上搜索最高总伤轴"
              >
                <Sparkles size={15} />
                {runningOpt ? '搜轴中…' : '自动搜轴取最高伤'}
              </button>
            </div>
          </section>
        </div>

        {/* 右侧：本次结果 + 保存数据 + 自动条状对比图 */}
        <div style={{ display: 'flex', flexDirection: 'column', gap: 14 }}>
          {lastResult ? (
            <>
              <DamageOverviewCard
                title={`本次测得伤害 · ${lastResult.sandbox.enemy_count}敌 · 无限HP · ${lastResult.sandbox.av_budget} AV${lastResult.sandbox.optimized ? ' · 已自动搜轴优化' : ''}`}
                totalDamage={lastResult.meta.total_damage}
                finalAv={lastResult.meta.final_av}
                damageIn150Av={lastResult.meta.damage_in_150av}
                peak150Av={lastResult.meta.peak_150av_damage}
                damageByOwner={lastResult.damage_by_owner}
                hitsByOwner={lastResult.hits_by_owner}
                damageByType={lastResult.damage_by_type}
                teamOrder={members.map((m) => m.name)}
              />

              {/* 保存当前结果条 */}
              <div className="ax-sb-save-bar">
                <input
                  type="text"
                  value={saveLabelDraft}
                  onChange={(e) => setSaveLabelDraft(e.target.value)}
                  placeholder="编辑标注条件（例如：E2S1 速度鞋 vs 攻击鞋）"
                />
                <button type="button" className="ax-btn is-primary is-sm" onClick={handleSaveCurrentRun}>
                  <BookmarkPlus size={14} />
                  保存数据用于对比
                </button>
              </div>

              {/* 可折叠动作轴明细 */}
              <section className="ax-sb-panel" style={{ padding: '10px 14px' }}>
                <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', flexWrap: 'wrap', gap: 8 }}>
                  <button
                    type="button"
                    className="ax-ff-calc-btn"
                    onClick={() => setShowTimeline((v) => !v)}
                  >
                    {showTimeline ? <ChevronDown size={14} /> : <ChevronRight size={14} />}
                    <span>展开本次 {lastResult.timeline.length} 条动作明细</span>
                  </button>
                  <div style={{ display: 'flex', gap: 6, flexWrap: 'wrap' }}>
                    {(['md', 'json', 'csv'] as const).map((fmt) => (
                      <button
                        key={fmt}
                        type="button"
                        className="ax-btn is-sm"
                        onClick={() =>
                          exportAxis(
                            fmt,
                            saveLabelDraft.trim() || buildConditionSummary(),
                            compactTimelineSteps(lastResult.timeline),
                            {
                              totalDamage: lastResult.meta.total_damage,
                              avBudget: lastResult.sandbox.av_budget,
                              policies: lastResult.sandbox.best_policies,
                            },
                          )
                        }
                      >
                        <Download size={12} />
                        导出轴 .{fmt}
                      </button>
                    ))}
                  </div>
                </div>
                {lastResult.sandbox.ally_targets && lastResult.sandbox.ally_targets.length > 0 && (
                  <div style={{ display: 'flex', flexWrap: 'wrap', gap: 6, fontSize: 12, marginBottom: 8 }}>
                    <span style={{ color: 'var(--ax-ink-muted)', fontWeight: 600 }}>队友目标优化：</span>
                    {lastResult.sandbox.ally_targets.map((note, idx) => (
                      <span key={idx} className="ax-badge">
                        {note}
                      </span>
                    ))}
                  </div>
                )}
                {showTimeline && (
                  <div className="ax-sb-timeline-list">
                    {lastResult.timeline.map((ev) => (
                      <div key={ev.seq} className="ax-sb-tl-row">
                        <span style={{ fontFamily: 'var(--ax-mono)', color: 'var(--ax-ink-muted)' }}>
                          {ev.av.toFixed(1)}
                        </span>
                        <strong style={{ overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}>
                          {ev.actor}
                        </strong>
                        <span className="ax-badge" style={{ justifyContent: 'center' }}>
                          {ev.action_type}
                        </span>
                        <span style={{ overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap', color: 'var(--ax-ink-muted)' }}>
                          {ev.skill_name}
                        </span>
                        <strong style={{ textAlign: 'right', fontFamily: 'var(--ax-mono)' }}>
                          {ev.damage > 0 ? Math.round(ev.damage).toLocaleString() : '—'}
                        </strong>
                      </div>
                    ))}
                  </div>
                )}
              </section>
            </>
          ) : (
            <section className="ax-sb-panel" style={{ alignItems: 'center', padding: '36px 20px', textAlign: 'center' }}>
              <Target size={36} color="var(--ax-rose)" style={{ opacity: 0.7 }} />
              <strong style={{ fontSize: 15 }}>改一次条件，测一次伤害，保存对比</strong>
              <span style={{ fontSize: 12.5, color: 'var(--ax-ink-muted)', maxWidth: 420 }}>
                在左侧选择木桩数量（1 / 3 / 5）、调整角色星魂 / 光锥叠影 / 遗器套装与词条，点击「运行 300 AV 测试」或「自动搜轴取最高伤」即可在这里查看完整伤害分布。
              </span>
            </section>
          )}

          {/* 自动条状图对比卡片 */}
          <section className="ax-sb-chart-card">
            <div className="ax-sb-chart-head">
              <div style={{ display: 'flex', alignItems: 'center', gap: 8 }}>
                <BarChart3 size={18} color="var(--ax-brand)" />
                <strong style={{ fontSize: 15 }}>保存数据 · 自动条状图对比</strong>
                <span className="ax-badge">{savedRuns.length} 条记录</span>
              </div>

              <div style={{ display: 'flex', flexWrap: 'wrap', gap: 6, alignItems: 'center' }}>
                <div className="ax-sb-seg-row">
                  {(
                    [
                      ['total_damage', '总伤害'],
                      ['dpav100', '每100AV'],
                      ['damage_in_150av', '150AV爆发'],
                    ] as Array<[ChartMetric, string]>
                  ).map(([k, lbl]) => (
                    <button
                      key={k}
                      type="button"
                      className={`ax-sb-seg-btn is-brand ${chartMetric === k ? 'is-active' : ''}`}
                      onClick={() => setChartMetric(k)}
                    >
                      {lbl}
                    </button>
                  ))}
                </div>
                <button
                  type="button"
                  className={`ax-sb-seg-btn ${chartMode === 'stacked' ? 'is-active' : ''}`}
                  onClick={() => setChartMode((m) => (m === 'total' ? 'stacked' : 'total'))}
                >
                  {chartMode === 'stacked' ? '堆叠占比' : '总伤单条'}
                </button>
                <button
                  type="button"
                  className="ax-sb-seg-btn"
                  onClick={() => setSortByValue((s) => !s)}
                >
                  {sortByValue ? '按高低排' : '按保存序'}
                </button>
                {savedRuns.length > 0 && (
                  <>
                    <button type="button" className="ax-btn is-sm" onClick={() => exportSavedRuns('csv')}>
                      <Download size={13} />
                      导出 CSV
                    </button>
                    <button type="button" className="ax-btn is-sm" onClick={() => exportSavedRuns('json')}>
                      <Download size={13} />
                      导出 JSON
                    </button>
                    <button
                      type="button"
                      className="ax-btn is-sm is-ghost"
                      onClick={() => {
                        setSavedRuns([]);
                        setBaselineRunId(null);
                      }}
                    >
                      <Trash2 size={13} />
                      清空
                    </button>
                  </>
                )}
              </div>
            </div>

            {visibleRuns.length === 0 ? (
              <div style={{ padding: '24px 8px', textAlign: 'center', fontSize: 13, color: 'var(--ax-ink-muted)' }}>
                暂无保存的数据。先测一次并点击「保存数据用于对比」，条状图会自动在此生成。
              </div>
            ) : (
              <>
                {chartMode === 'stacked' && allOwnerNames.length > 0 && (
                  <div style={{ display: 'flex', flexWrap: 'wrap', gap: 12, fontSize: 12 }}>
                    {allOwnerNames.map((nm, i) => (
                      <span key={nm} style={{ display: 'inline-flex', alignItems: 'center', gap: 5 }}>
                        <i className="ax-ff-dot" style={{ background: MEMBER_SLOT_COLORS[i % MEMBER_SLOT_COLORS.length] }} />
                        {nm}
                      </span>
                    ))}
                  </div>
                )}

                <div className="ax-sb-chart-rows">
                  {visibleRuns.map((run) => {
                    const val = run[chartMetric];
                    const widthPct = Math.max(1.5, (val / maxChartVal) * 100);
                    const isBase = baselineRun?.id === run.id;
                    const baseVal = baselineRun ? baselineRun[chartMetric] : val;
                    const relPct = baseVal > 0 ? ((val - baseVal) / baseVal) * 100 : 0;
                    const ratio = baseVal > 0 ? val / baseVal : 1;
                    const baseLinePos = baseVal > 0 ? Math.min(100, (baseVal / maxChartVal) * 100) : 0;
                    return (
                      <div key={run.id} className="ax-sb-bar-row">
                        <div className="ax-sb-bar-label">
                          <span className="ax-sb-bar-label-text" title={run.label}>
                            {run.label}
                          </span>
                          <span className="ax-sb-bar-sub">
                            {run.enemy_count}敌 · {run.av_budget}AV · {run.weakness_match ? '匹配弱点' : '20%抗'}
                            {run.optimized ? ' · 自动最优' : ''}
                          </span>
                        </div>

                        <div className="ax-sb-bar-track">
                          {chartMode === 'total' || chartMetric !== 'total_damage' ? (
                            <div
                              className={`ax-sb-bar-fill ${isBase ? 'is-baseline' : ''}`}
                              style={{ width: `${widthPct}%` }}
                              title={`${run.label}: ${Math.round(val).toLocaleString()}`}
                            />
                          ) : (
                            allOwnerNames.map((nm, idx) => {
                              const part = Math.max(0, run.damage_by_owner[nm] ?? 0);
                              const partW = (part / maxChartVal) * 100;
                              if (partW <= 0.1) return null;
                              return (
                                <div
                                  key={nm}
                                  className="ax-sb-bar-stack-seg"
                                  style={{
                                    width: `${partW}%`,
                                    background: MEMBER_SLOT_COLORS[idx % MEMBER_SLOT_COLORS.length],
                                  }}
                                  title={`${nm}: ${Math.round(part).toLocaleString()}`}
                                />
                              );
                            })
                          )}
                          {!isBase && baseLinePos > 0 && baseLinePos < 100 && (
                            <div className="ax-sb-baseline-line" style={{ left: `${baseLinePos}%` }} />
                          )}
                        </div>

                        <div className="ax-sb-bar-val">
                          <span>{Math.round(val).toLocaleString()}</span>
                          {isBase ? (
                            <span className="ax-sb-delta-pill is-base">基准</span>
                          ) : (
                            <span className={`ax-sb-delta-pill ${relPct >= 0 ? 'is-up' : 'is-down'}`}>
                              {relPct >= 0 ? `+${relPct.toFixed(1)}%` : `${relPct.toFixed(1)}%`} ({ratio.toFixed(2)}×)
                            </span>
                          )}
                        </div>
                      </div>
                    );
                  })}
                </div>
              </>
            )}

            {/* 可编辑标注条件的保存列表 */}
            {savedRuns.length > 0 && (
              <div className="ax-sb-saved-table">
                <span style={{ fontSize: 12, fontWeight: 700, color: 'var(--ax-ink-muted)' }}>
                  管理保存的记录（可直接编辑标注条件）
                </span>
                {savedRuns.map((run) => {
                  const isBase = baselineRun?.id === run.id;
                  const hidden = Boolean(hiddenRunIds[run.id]);
                  return (
                    <div key={run.id} className="ax-sb-saved-row">
                      <input
                        type="checkbox"
                        checked={!hidden}
                        onChange={() =>
                          setHiddenRunIds((prev) => ({ ...prev, [run.id]: !prev[run.id] }))
                        }
                        title="是否在条状图中显示"
                      />
                      <input
                        type="text"
                        value={run.label}
                        onChange={(e) => updateRunLabel(run.id, e.target.value)}
                        aria-label="编辑标注条件"
                      />
                      <span style={{ fontFamily: 'var(--ax-mono)', fontSize: 12, fontWeight: 700 }}>
                        {Math.round(run.total_damage).toLocaleString()}
                      </span>
                      {run.timeline && run.timeline.length > 0 && (
                        <>
                          <button
                            type="button"
                            className="ax-btn is-sm"
                            onClick={() =>
                              setViewingRun({
                                label: run.label,
                                timeline: run.timeline ?? [],
                                totalDamage: run.total_damage,
                                avBudget: run.av_budget,
                                policies: run.best_policies,
                              })
                            }
                            title="回看该条记录保存时的完整动作轴"
                          >
                            <Eye size={12} />
                            查看轴
                          </button>
                          <button
                            type="button"
                            className="ax-btn is-sm"
                            onClick={() =>
                              exportAxis('md', run.label, run.timeline ?? [], {
                                totalDamage: run.total_damage,
                                avBudget: run.av_budget,
                                policies: run.best_policies,
                              })
                            }
                            title="导出该条记录的动作轴 Markdown"
                          >
                            <Download size={12} />
                            导出轴
                          </button>
                        </>
                      )}
                      <button
                        type="button"
                        className={`ax-btn is-sm ${isBase ? 'is-brand' : ''}`}
                        onClick={() => setBaselineRunId(run.id)}
                        title="设为对比基准（计算增幅百分比）"
                      >
                        <Flag size={12} />
                        {isBase ? '当前基准' : '设为基准'}
                      </button>
                      <button
                        type="button"
                        className="ax-btn is-sm is-ghost"
                        onClick={() => deleteRun(run.id)}
                        title="删除记录"
                      >
                        <Trash2 size={13} />
                      </button>
                    </div>
                  );
                })}
              </div>
            )}
          </section>
        </div>
      </div>

      {/* 已保存记录动作轴回看弹窗 */}
      {viewingRun && (
        <div className="ax-sb-modal-mask" onClick={() => setViewingRun(null)}>
          <div className="ax-sb-modal" onClick={(e) => e.stopPropagation()}>
            <div style={{ display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 10 }}>
              <div style={{ minWidth: 0 }}>
                <strong style={{ fontSize: 15 }}>{viewingRun.label}</strong>
                <div style={{ fontSize: 12, color: 'var(--ax-ink-muted)', marginTop: 2 }}>
                  总伤 {Math.round(viewingRun.totalDamage).toLocaleString()} · {viewingRun.avBudget} AV · {viewingRun.timeline.length} 步
                  {Object.keys(viewingRun.policies).length > 0 && (
                    <> · 策略：{Object.entries(viewingRun.policies).map(([k, v]) => `${k}=${v}`).join(' / ')}</>
                  )}
                </div>
              </div>
              <div style={{ display: 'flex', gap: 6, flexShrink: 0 }}>
                {(['md', 'json', 'csv'] as const).map((fmt) => (
                  <button
                    key={fmt}
                    type="button"
                    className="ax-btn is-sm"
                    onClick={() =>
                      exportAxis(fmt, viewingRun.label, viewingRun.timeline, {
                        totalDamage: viewingRun.totalDamage,
                        avBudget: viewingRun.avBudget,
                        policies: viewingRun.policies,
                      })
                    }
                  >
                    <Download size={12} />
                    .{fmt}
                  </button>
                ))}
                <button type="button" className="ax-btn is-sm is-ghost" onClick={() => setViewingRun(null)}>
                  <X size={15} />
                </button>
              </div>
            </div>
            <div className="ax-sb-timeline-list" style={{ maxHeight: '62vh' }}>
              {viewingRun.timeline.map((ev) => (
                <div key={ev.seq} className="ax-sb-tl-row">
                  <span style={{ fontFamily: 'var(--ax-mono)', color: 'var(--ax-ink-muted)' }}>
                    {ev.av.toFixed(1)}
                  </span>
                  <strong style={{ overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}>
                    {ev.actor}
                  </strong>
                  <span className="ax-badge" style={{ justifyContent: 'center' }}>
                    {ev.action_type}
                  </span>
                  <span style={{ overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap', color: 'var(--ax-ink-muted)' }}>
                    {ev.skill_name}
                    {ev.targets && ev.targets.length > 0 ? ` → ${ev.targets.join('/')}` : ''}
                  </span>
                  <strong style={{ textAlign: 'right', fontFamily: 'var(--ax-mono)' }}>
                    {ev.damage > 0 ? Math.round(ev.damage).toLocaleString() : '—'}
                  </strong>
                </div>
              ))}
            </div>
          </div>
        </div>
      )}
    </div>
  );
};
