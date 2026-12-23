import React, { createContext, useCallback, useContext, useEffect, useMemo, useState } from 'react';
import type {
  AxisSnapshot,
  HitSensitivityReport,
  ManualDecision,
  ManualStepResponse,
  MemberSummary,
  OptimizeResult,
  PlanLock,
  ReconcileSummary,
  RemainingEnemyInfo,
  RotationPlan,
  RoutePage,
  SampleLogItem,
  SavedTeam,
  SimulateResponse,
  TimelineAction,
  WorkspaceSession,
} from '../types';
import {
  analyzeLogOnServer,
  fetchSamples,
  getStoredApiUrl,
  probeBackendHealth,
  reconcileLogOnServer,
  sensitivityOnServer,
  setStoredApiUrl,
  simulateOnServer,
  stepManualOnServer,
} from '../lib/api';
import { DEMO_SESSION } from '../lib/demoData';
import {
  buildClientExportPayload,
  downloadTextFile,
  formatExportCsv,
  formatExportJson,
  formatExportMarkdown,
} from '../lib/exporters';
import { parseV2LogOffline } from '../lib/v2LogParser';

const MANUAL_STORAGE_KEY = 'astral_axis_manual_state_v1';
const THEME_STORAGE_KEY = 'astral_axis_theme_v1';
const SAVED_TEAMS_STORAGE_KEY = 'astral_axis_saved_teams_v1';

function loadSavedTeamsFromStorage(): SavedTeam[] {
  try {
    const raw = localStorage.getItem(SAVED_TEAMS_STORAGE_KEY);
    if (!raw) return [];
    const parsed = JSON.parse(raw);
    return Array.isArray(parsed) ? (parsed as SavedTeam[]) : [];
  } catch {
    return [];
  }
}

function buildTeamSignature(sess: WorkspaceSession): string {
  const members = sess.characters
    .map((c) => `${c.uid}e${c.eidolon}l${c.light_cone?.id ?? 0}r${c.light_cone?.rank ?? 0}s${Math.round(c.stats.spd.total)}`)
    .join(',');
  return `${sess.meta.stage_id}|${members}`;
}

function buildDefaultTeamName(sess: WorkspaceSession): string {
  const names = sess.characters.map((c) => c.name).filter(Boolean);
  if (!names.length) return `队伍 #${sess.meta.stage_id}`;
  return names.join(' / ');
}

interface SavedManualProgress {
  stageId: number;
  filename: string;
  prefixUntilSeq: number;
  prefixPlan: RotationPlan | null;
  decisions: ManualDecision[];
}

function parseHashRoute(): RoutePage {
  const h = (window.location.hash || '').replace(/^#\/?/, '').split('?')[0].toLowerCase();
  if (h === 'timeline' || h === 'battle' || h === 'upload' || h === 'sandbox') return h;
  return 'upload';
}

function clonePlan(plan: RotationPlan): RotationPlan {
  return JSON.parse(JSON.stringify(plan)) as RotationPlan;
}

interface WorkspaceContextValue {
  route: RoutePage;
  navigate: (next: RoutePage) => void;
  theme: 'light' | 'dark';
  toggleTheme: () => void;
  backendOk: boolean;
  backendChecking: boolean;
  apiBaseUrl: string;
  abilitiesIndexed: number;
  cpuCount: number;
  defaultWorkers: number;
  refreshBackend: (explicitUrl?: string) => Promise<boolean>;
  samples: SampleLogItem[];
  charDbJson: Record<string, unknown> | null;
  charDbFilename: string | null;
  setCharDbFile: (filename: string, rawJson: Record<string, unknown>) => void;
  savedTeams: SavedTeam[];
  activeTeamId: string | null;
  selectSavedTeam: (id: string) => void;
  renameSavedTeam: (id: string, name: string) => void;
  deleteSavedTeam: (id: string) => void;
  session: WorkspaceSession | null;
  rawLogText: string | null;
  activeSampleFile: string | null;
  loadingSession: boolean;
  simulating: boolean;
  reconciling: boolean;
  errorBanner: string | null;
  clearError: () => void;
  plan: RotationPlan | null;
  baselinePlan: RotationPlan | null;
  simResult: SimulateResponse | null;
  optimizeResult: OptimizeResult | null;
  preOptimizeAxis: AxisSnapshot | null;
  setOptimizeResult: (res: OptimizeResult | null) => void;
  capturePreOptimizeAxis: () => void;
  reconcileReport: ReconcileSummary | null;
  sensitivityReport: HitSensitivityReport | null;
  activeTimeline: TimelineAction[];
  activeDamageByOwner: Record<string, number>;
  activeHitsByOwner: Record<string, number>;
  activeDamageByType: Record<string, number>;
  activeMemberSummaries: MemberSummary[];
  activeRemainingEnemies: RemainingEnemyInfo[];
  activeMeta: WorkspaceSession['meta'] | null;
  loadLogFile: (text: string, filename: string) => Promise<void>;
  loadSampleLog: (sampleFile: string) => Promise<void>;
  loadDemoSession: () => void;
  runReconcile: () => Promise<void>;
  simulateWithPlan: (nextPlan: RotationPlan) => Promise<void>;
  resetPlanToBaseline: () => Promise<void>;
  applyPlanLock: (lock: PlanLock | undefined) => Promise<void>;
  adoptOptimizedPlan: () => Promise<void>;
  runSensitivityCheck: () => Promise<void>;
  exportTimeline: (fmt: 'json' | 'md' | 'csv') => void;
  // Page 3 手动排轴
  manualStepData: ManualStepResponse | null;
  manualDecisions: ManualDecision[];
  manualPrefixSeq: number;
  manualBusy: boolean;
  manualUseRng: boolean;
  manualSeed: number;
  setManualRngConfig: (useRng: boolean, seed?: number) => Promise<void>;
  startManualBattle: (opts?: {
    prefixUntilSeq?: number;
    prefixPlan?: RotationPlan | null;
    decisions?: ManualDecision[];
    useRng?: boolean;
    seed?: number;
  }) => Promise<void>;
  submitManualDecision: (dec: ManualDecision) => Promise<void>;
  undoManualDecision: () => Promise<void>;
  resetManualBattle: () => Promise<void>;
  autoFinishManualBattle: () => Promise<void>;
  jumpToManualFromAction: (seq: number) => Promise<void>;
  applyManualPlanToTimeline: () => Promise<void>;
}

const WorkspaceContext = createContext<WorkspaceContextValue | null>(null);

export const WorkspaceProvider: React.FC<{ children: React.ReactNode }> = ({ children }) => {
  const [route, setRoute] = useState<RoutePage>(() => parseHashRoute());
  const [theme, setTheme] = useState<'light' | 'dark'>(() => {
    try {
      const saved = localStorage.getItem(THEME_STORAGE_KEY);
      return saved === 'dark' ? 'dark' : 'light';
    } catch {
      return 'light';
    }
  });

  const [backendOk, setBackendOk] = useState(false);
  const [backendChecking, setBackendChecking] = useState(true);
  const [apiBaseUrl, setApiBaseUrl] = useState(() => getStoredApiUrl() || 'http://127.0.0.1:8765');
  const [abilitiesIndexed, setAbilitiesIndexed] = useState(0);
  const [cpuCount, setCpuCount] = useState(8);
  const [defaultWorkers, setDefaultWorkers] = useState(4);
  const [samples, setSamples] = useState<SampleLogItem[]>([]);

  const [charDbJson, setCharDbJson] = useState<Record<string, unknown> | null>(null);
  const [charDbFilename, setCharDbFilename] = useState<string | null>(null);
  const [savedTeams, setSavedTeams] = useState<SavedTeam[]>(() => loadSavedTeamsFromStorage());
  const [activeTeamId, setActiveTeamId] = useState<string | null>(null);

  useEffect(() => {
    try {
      localStorage.setItem(SAVED_TEAMS_STORAGE_KEY, JSON.stringify(savedTeams));
    } catch {
      // ignore storage errors
    }
  }, [savedTeams]);

  const [session, setSession] = useState<WorkspaceSession | null>(null);
  const [rawLogText, setRawLogText] = useState<string | null>(null);
  const [activeSampleFile, setActiveSampleFile] = useState<string | null>(null);
  const [loadingSession, setLoadingSession] = useState(false);
  const [simulating, setSimulating] = useState(false);
  const [reconciling, setReconciling] = useState(false);
  const [errorBanner, setErrorBanner] = useState<string | null>(null);

  const [plan, setPlan] = useState<RotationPlan | null>(null);
  const [baselinePlan, setBaselinePlan] = useState<RotationPlan | null>(null);
  const [simResult, setSimResult] = useState<SimulateResponse | null>(null);
  const [optimizeResult, setOptimizeResult] = useState<OptimizeResult | null>(null);
  const [preOptimizeAxis, setPreOptimizeAxis] = useState<AxisSnapshot | null>(null);
  const [reconcileReport, setReconcileReport] = useState<ReconcileSummary | null>(null);
  const [sensitivityReport, setSensitivityReport] = useState<HitSensitivityReport | null>(null);

  const [manualStepData, setManualStepData] = useState<ManualStepResponse | null>(null);
  const [manualDecisions, setManualDecisions] = useState<ManualDecision[]>([]);
  const [manualPrefixSeq, setManualPrefixSeq] = useState(0);
  const [manualPrefixPlan, setManualPrefixPlan] = useState<RotationPlan | null>(null);
  const [manualBusy, setManualBusy] = useState(false);
  const [manualUseRng, setManualUseRng] = useState(true);
  const [manualSeed, setManualSeed] = useState(42);

  // Hash routing sync
  useEffect(() => {
    const onHashChange = () => setRoute(parseHashRoute());
    window.addEventListener('hashchange', onHashChange);
    if (!window.location.hash) {
      window.location.hash = '#/upload';
    }
    return () => window.removeEventListener('hashchange', onHashChange);
  }, []);

  // Theme sync
  useEffect(() => {
    document.documentElement.dataset.theme = theme;
    try {
      localStorage.setItem(THEME_STORAGE_KEY, theme);
    } catch {
      // ignore
    }
  }, [theme]);

  const navigate = useCallback((next: RoutePage) => {
    window.location.hash = `#/${next}`;
    setRoute(next);
  }, []);

  const toggleTheme = useCallback(() => {
    setTheme((prev) => (prev === 'light' ? 'dark' : 'light'));
  }, []);

  const refreshBackend = useCallback(async (explicitUrl?: string) => {
    setBackendChecking(true);
    if (explicitUrl !== undefined) {
      setStoredApiUrl(explicitUrl);
    }
    const probe = await probeBackendHealth(explicitUrl);
    setBackendOk(probe.ok);
    setApiBaseUrl(probe.baseUrl);
    setAbilitiesIndexed(probe.abilitiesIndexed ?? 0);
    if (probe.cpuCount && probe.cpuCount > 0) setCpuCount(probe.cpuCount);
    if (probe.defaultWorkers && probe.defaultWorkers > 0) setDefaultWorkers(probe.defaultWorkers);
    setBackendChecking(false);
    if (probe.ok) {
      try {
        const list = await fetchSamples(probe.baseUrl);
        setSamples(list);
      } catch {
        setSamples([]);
      }
    }
    return probe.ok;
  }, []);

  useEffect(() => {
    void refreshBackend();
  }, [refreshBackend]);

  const applyNewSession = useCallback(
    (sess: WorkspaceSession, rawText: string | null, sampleName: string | null, autoSaveTeam = true) => {
      setSession(sess);
      setRawLogText(rawText);
      setActiveSampleFile(sampleName);
      const baseP = clonePlan(sess.inferred_plan);
      setPlan(baseP);
      setBaselinePlan(clonePlan(baseP));
      setSimResult(null);
      setOptimizeResult(null);
      setPreOptimizeAxis(null);
      setReconcileReport(null);
      setSensitivityReport(null);
      setManualStepData(null);
      setManualDecisions([]);
      setManualPrefixSeq(0);
      setManualPrefixPlan(null);
      setErrorBanner(null);

      if (autoSaveTeam && sess.characters.length > 0 && sess.pre_battle_team.length > 0) {
        const sig = buildTeamSignature(sess);
        setSavedTeams((prev) => {
          const existing = prev.find((t) => t.signature === sig);
          if (existing) {
            setActiveTeamId(existing.id);
            return prev.map((t) =>
              t.id === existing.id
                ? {
                    ...t,
                    meta: sess.meta,
                    characters: sess.characters,
                    pre_battle_team: sess.pre_battle_team,
                    inferred_plan: clonePlan(sess.inferred_plan),
                  }
                : t,
            );
          }
          const newId = `team-${Date.now()}-${Math.random().toString(36).slice(2, 6)}`;
          const newTeam: SavedTeam = {
            id: newId,
            name: buildDefaultTeamName(sess),
            signature: sig,
            created_at: Date.now(),
            meta: sess.meta,
            characters: sess.characters,
            pre_battle_team: sess.pre_battle_team,
            inferred_plan: clonePlan(sess.inferred_plan),
          };
          setActiveTeamId(newId);
          return [newTeam, ...prev].slice(0, 30);
        });
      }
    },
    [],
  );

  const selectSavedTeam = useCallback(
    (id: string) => {
      const target = savedTeams.find((t) => t.id === id);
      if (!target) return;
      setActiveTeamId(target.id);
      const sess: WorkspaceSession = {
        meta: target.meta,
        pre_battle_team: target.pre_battle_team,
        characters: target.characters,
        timeline: [],
        damage_by_owner: {},
        damage_by_type: {},
        inferred_plan: clonePlan(target.inferred_plan),
        source_kind: 'vm',
      };
      applyNewSession(sess, null, null, false);
    },
    [applyNewSession, savedTeams],
  );

  const renameSavedTeam = useCallback((id: string, name: string) => {
    setSavedTeams((prev) => prev.map((t) => (t.id === id ? { ...t, name } : t)));
  }, []);

  const deleteSavedTeam = useCallback(
    (id: string) => {
      setSavedTeams((prev) => prev.filter((t) => t.id !== id));
      if (activeTeamId === id) setActiveTeamId(null);
    },
    [activeTeamId],
  );

  const loadLogFile = useCallback(
    async (text: string, filename: string) => {
      setLoadingSession(true);
      setErrorBanner(null);
      try {
        let sess: WorkspaceSession;
        if (backendOk) {
          try {
            sess = await analyzeLogOnServer(apiBaseUrl, {
              log_text: text,
              filename,
              char_db_json: charDbJson,
            });
          } catch {
            sess = parseV2LogOffline(text, filename, charDbJson);
          }
        } else {
          sess = parseV2LogOffline(text, filename, charDbJson);
        }
        applyNewSession(sess, text, null);
      } catch (err) {
        setErrorBanner((err as Error).message || '解析日志失败');
      } finally {
        setLoadingSession(false);
      }
    },
    [apiBaseUrl, applyNewSession, backendOk, charDbJson],
  );

  const loadSampleLog = useCallback(
    async (sampleFile: string) => {
      if (!backendOk) {
        setErrorBanner('当前未连接本地 Python VM 引擎，无法加载仓库样本；请直接拖入本地 .jsonl 或体验离线演示轴。');
        return;
      }
      setLoadingSession(true);
      setErrorBanner(null);
      try {
        const sess = await analyzeLogOnServer(apiBaseUrl, {
          sample_file: sampleFile,
          char_db_json: charDbJson,
        });
        applyNewSession(sess, null, sampleFile);
      } catch (err) {
        setErrorBanner((err as Error).message || '加载样本日志失败');
      } finally {
        setLoadingSession(false);
      }
    },
    [apiBaseUrl, applyNewSession, backendOk, charDbJson],
  );

  const loadDemoSession = useCallback(() => {
    if (backendOk) {
      void loadSampleLog('风堇知更鸟•晴歌缇宝长夜月混沌回忆.jsonl');
      return;
    }
    applyNewSession(DEMO_SESSION, null, null);
  }, [applyNewSession, backendOk, loadSampleLog]);

  const setCharDbFile = useCallback(
    (filename: string, rawJson: Record<string, unknown>) => {
      setCharDbFilename(filename);
      setCharDbJson(rawJson);
      if (rawLogText && session?.meta.filename) {
        void loadLogFile(rawLogText, session.meta.filename);
      }
    },
    [loadLogFile, rawLogText, session?.meta.filename],
  );

  const runReconcile = useCallback(async () => {
    if (!session) return;
    if (!backendOk) {
      setErrorBanner('请先启动本地 Python VM 引擎（scripts/run_web_server.py）再执行官方对账复核。');
      return;
    }
    if (!rawLogText && !activeSampleFile) {
      setErrorBanner('内置演示样板不包含原始 Veritas 事件流，请导入真实 V2 .jsonl 或选择仓库样本进行对账。');
      return;
    }
    setReconciling(true);
    setErrorBanner(null);
    try {
      const rep = await reconcileLogOnServer(
        apiBaseUrl,
        activeSampleFile
          ? { sample_file: activeSampleFile }
          : { log_text: rawLogText || '', filename: session.meta.filename || 'uploaded.jsonl' },
      );
      setReconcileReport(rep);
    } catch (err) {
      setErrorBanner((err as Error).message || '官方对账失败');
    } finally {
      setReconciling(false);
    }
  }, [activeSampleFile, apiBaseUrl, backendOk, rawLogText, session]);

  const simulateWithPlan = useCallback(
    async (nextPlan: RotationPlan) => {
      setPlan(nextPlan);
      if (!session || !session.pre_battle_team.length) return;
      if (!backendOk) {
        setErrorBanner('当前处于纯静态离线模式：已记录方案改动；连接本地 FastAPI VM 引擎即可实时重算新行动轴。');
        return;
      }
      setSimulating(true);
      setErrorBanner(null);
      try {
        const res = await simulateOnServer(apiBaseUrl, {
          stage_id: session.meta.stage_id,
          pre_battle_team: session.pre_battle_team,
          extra_maze_buff_ids: session.meta.extra_maze_buff_ids ?? session.meta.maze_buff_ids ?? [],
          technique_users: session.meta.technique_users,
          entry_element: session.meta.entry_element ?? undefined,
          entry_toughness: session.meta.entry_toughness,
          team_leader: session.meta.team_leader ?? undefined,
          enemy_retarget_overrides: session.meta.enemy_retarget_overrides,
          plan: nextPlan,
          av_budget: Math.max(450, (session.meta.final_av || 300) + 120),
        });
        setSimResult(res);
      } catch (err) {
        setErrorBanner((err as Error).message || 'VM 重算失败');
      } finally {
        setSimulating(false);
      }
    },
    [apiBaseUrl, backendOk, session],
  );

  const capturePreOptimizeAxis = useCallback(() => {
    if (simResult) {
      setPreOptimizeAxis({
        meta: simResult.meta,
        timeline: simResult.timeline,
        damage_by_owner: simResult.damage_by_owner,
        damage_by_type: simResult.damage_by_type,
        plan: plan ? clonePlan(plan) : null,
        source: 'sim',
      });
      return;
    }
    if (session) {
      setPreOptimizeAxis({
        meta: session.meta,
        timeline: session.timeline,
        damage_by_owner: session.damage_by_owner,
        damage_by_type: session.damage_by_type,
        plan: plan ? clonePlan(plan) : null,
        source: 'log',
      });
    }
  }, [plan, session, simResult]);

  const resetPlanToBaseline = useCallback(async () => {
    if (!baselinePlan) return;
    setSimResult(null);
    setOptimizeResult(null);
    setPreOptimizeAxis(null);
    setPlan(clonePlan(baselinePlan));
  }, [baselinePlan]);

  const applyPlanLock = useCallback(
    async (lock: PlanLock | undefined) => {
      if (!plan) return;
      const updated: RotationPlan = { ...plan, lock };
      setPlan(updated);
    },
    [plan],
  );

  const adoptOptimizedPlan = useCallback(async () => {
    if (!optimizeResult) return;
    const nextPlan = clonePlan(optimizeResult.simplified_plan);
    setPlan(nextPlan);
    setSimResult(optimizeResult.optimized);
    if (optimizeResult.sensitivity) {
      setSensitivityReport(optimizeResult.sensitivity);
    }
  }, [optimizeResult]);

  const runSensitivityCheck = useCallback(async () => {
    if (!session || !plan || !session.pre_battle_team.length) return;
    if (!backendOk) {
      setErrorBanner('受击敏感度分析需要连接本地 Python VM 引擎。');
      return;
    }
    setSimulating(true);
    setErrorBanner(null);
    try {
      const rep = await sensitivityOnServer(apiBaseUrl, {
        stage_id: session.meta.stage_id,
        pre_battle_team: session.pre_battle_team,
        extra_maze_buff_ids: session.meta.extra_maze_buff_ids ?? session.meta.maze_buff_ids ?? [],
        technique_users: session.meta.technique_users,
        entry_element: session.meta.entry_element ?? undefined,
        entry_toughness: session.meta.entry_toughness,
        team_leader: session.meta.team_leader ?? undefined,
        plan,
        max_hits: 8,
        mc_runs: 0,
      });
      setSensitivityReport(rep);
    } catch (err) {
      setErrorBanner((err as Error).message || '受击敏感度分析失败');
    } finally {
      setSimulating(false);
    }
  }, [apiBaseUrl, backendOk, plan, session]);

  const activeTimeline = useMemo(
    () => simResult?.timeline ?? session?.timeline ?? [],
    [session?.timeline, simResult?.timeline],
  );
  const activeDamageByOwner = useMemo(
    () => simResult?.damage_by_owner ?? session?.damage_by_owner ?? {},
    [session?.damage_by_owner, simResult?.damage_by_owner],
  );
  const activeHitsByOwner = useMemo(
    () => simResult?.hits_by_owner ?? {},
    [simResult?.hits_by_owner],
  );
  const activeMemberSummaries = useMemo(
    () => simResult?.member_summaries ?? [],
    [simResult?.member_summaries],
  );
  const activeRemainingEnemies = useMemo(
    () => simResult?.remaining_enemies ?? [],
    [simResult?.remaining_enemies],
  );
  const activeDamageByType = useMemo(
    () => simResult?.damage_by_type ?? session?.damage_by_type ?? {},
    [session?.damage_by_type, simResult?.damage_by_type],
  );
  const activeMeta = useMemo(
    () => simResult?.meta ?? session?.meta ?? null,
    [session?.meta, simResult?.meta],
  );

  const exportTimeline = useCallback(
    (fmt: 'json' | 'md' | 'csv') => {
      if (!activeMeta || !session) return;
      const payload = buildClientExportPayload({
        meta: activeMeta,
        team: session.characters,
        plan,
        damageByOwner: activeDamageByOwner,
        damageByType: activeDamageByType,
        reasons: optimizeResult?.reasons ?? [],
        timeline: activeTimeline,
      });
      const sid = activeMeta.stage_id || 'stage';
      if (fmt === 'json') {
        downloadTextFile(`astral_axis_${sid}.json`, formatExportJson(payload), 'application/json;charset=utf-8');
      } else if (fmt === 'md') {
        downloadTextFile(`astral_axis_${sid}.md`, formatExportMarkdown(payload), 'text/markdown;charset=utf-8');
      } else {
        downloadTextFile(`astral_axis_${sid}.csv`, formatExportCsv(payload), 'text/csv;charset=utf-8');
      }
    },
    [activeDamageByOwner, activeDamageByType, activeMeta, activeTimeline, optimizeResult?.reasons, plan, session],
  );

  // Page 3 手动排轴控制与持久化
  const persistManualProgress = useCallback(
    (decisions: ManualDecision[], prefixSeq: number, prefPlan: RotationPlan | null) => {
      if (!session) return;
      try {
        const data: SavedManualProgress = {
          stageId: session.meta.stage_id,
          filename: session.meta.filename || '',
          prefixUntilSeq: prefixSeq,
          prefixPlan: prefPlan,
          decisions,
        };
        localStorage.setItem(MANUAL_STORAGE_KEY, JSON.stringify(data));
      } catch {
        // ignore
      }
    },
    [session],
  );

  const executeManualStep = useCallback(
    async (
      decisions: ManualDecision[],
      prefixSeq: number,
      prefPlan: RotationPlan | null,
      autoFinish = false,
      rngOverride?: { useRng?: boolean; seed?: number },
    ) => {
      if (!session || !session.pre_battle_team.length) return;
      if (!backendOk) {
        setErrorBanner('手动排轴需要连接本地服务，请先启动本地服务后再试。');
        return;
      }
      const effUseRng = rngOverride?.useRng ?? manualUseRng;
      const effSeed = rngOverride?.seed ?? manualSeed;
      setManualBusy(true);
      setErrorBanner(null);
      try {
        const resp = await stepManualOnServer(apiBaseUrl, {
          stage_id: session.meta.stage_id,
          pre_battle_team: session.pre_battle_team,
          extra_maze_buff_ids: session.meta.extra_maze_buff_ids ?? session.meta.maze_buff_ids ?? [],
          technique_users: session.meta.technique_users,
          entry_element: session.meta.entry_element ?? undefined,
          entry_toughness: session.meta.entry_toughness,
          team_leader: session.meta.team_leader ?? undefined,
          enemy_retarget_overrides: session.meta.enemy_retarget_overrides,
          prefix_plan: prefPlan,
          prefix_until_seq: prefixSeq,
          decisions,
          auto_finish: autoFinish,
          pause_ult_windows: false,
          use_rng: effUseRng,
          seed: effSeed,
          av_budget: Math.max(450, (session.meta.final_av || 300) + 150),
        });
        setManualStepData(resp);
        setManualDecisions(decisions);
        setManualPrefixSeq(prefixSeq);
        setManualPrefixPlan(prefPlan);
        setManualUseRng(effUseRng);
        setManualSeed(effSeed);
        persistManualProgress(decisions, prefixSeq, prefPlan);
      } catch (err) {
        setErrorBanner((err as Error).message || '手动排轴推进失败');
      } finally {
        setManualBusy(false);
      }
    },
    [apiBaseUrl, backendOk, manualSeed, manualUseRng, persistManualProgress, session],
  );

  const setManualRngConfig = useCallback(
    async (useRng: boolean, seed?: number) => {
      const nextSeed = seed ?? manualSeed;
      setManualUseRng(useRng);
      setManualSeed(nextSeed);
      if (session && session.pre_battle_team.length > 0 && backendOk) {
        await executeManualStep(manualDecisions, manualPrefixSeq, manualPrefixPlan, false, {
          useRng,
          seed: nextSeed,
        });
      }
    },
    [
      backendOk,
      executeManualStep,
      manualDecisions,
      manualPrefixPlan,
      manualPrefixSeq,
      manualSeed,
      session,
    ],
  );

  const startManualBattle = useCallback(
    async (opts?: {
      prefixUntilSeq?: number;
      prefixPlan?: RotationPlan | null;
      decisions?: ManualDecision[];
      useRng?: boolean;
      seed?: number;
    }) => {
      if (!session || !session.pre_battle_team.length) return;
      let nextDecisions = opts?.decisions ?? [];
      let nextPrefix = opts?.prefixUntilSeq ?? 0;
      let nextPrefPlan = opts?.prefixPlan !== undefined ? opts.prefixPlan : plan;

      if (!opts) {
        try {
          const rawSaved = localStorage.getItem(MANUAL_STORAGE_KEY);
          if (rawSaved) {
            const parsed = JSON.parse(rawSaved) as SavedManualProgress;
            if (parsed.stageId === session.meta.stage_id && parsed.filename === (session.meta.filename || '')) {
              nextDecisions = parsed.decisions || [];
              nextPrefix = parsed.prefixUntilSeq || 0;
              nextPrefPlan = parsed.prefixPlan ?? plan;
            }
          }
        } catch {
          // ignore
        }
      }
      await executeManualStep(
        nextDecisions,
        nextPrefix,
        nextPrefPlan,
        false,
        opts?.useRng !== undefined || opts?.seed !== undefined
          ? { useRng: opts.useRng, seed: opts.seed }
          : undefined,
      );
    },
    [executeManualStep, plan, session],
  );

  const submitManualDecision = useCallback(
    async (dec: ManualDecision) => {
      const next = [...manualDecisions, dec];
      await executeManualStep(next, manualPrefixSeq, manualPrefixPlan, false);
    },
    [executeManualStep, manualDecisions, manualPrefixPlan, manualPrefixSeq],
  );

  const undoManualDecision = useCallback(async () => {
    if (!manualDecisions.length) return;
    const next = manualDecisions.slice(0, -1);
    await executeManualStep(next, manualPrefixSeq, manualPrefixPlan, false);
  }, [executeManualStep, manualDecisions, manualPrefixPlan, manualPrefixSeq]);

  const resetManualBattle = useCallback(async () => {
    await executeManualStep([], 0, plan, false);
  }, [executeManualStep, plan]);

  const autoFinishManualBattle = useCallback(async () => {
    await executeManualStep(manualDecisions, manualPrefixSeq, manualPrefixPlan, true);
  }, [executeManualStep, manualDecisions, manualPrefixPlan, manualPrefixSeq]);

  const jumpToManualFromAction = useCallback(
    async (seq: number) => {
      const prefixUntil = Math.max(0, seq - 1);
      navigate('battle');
      await executeManualStep([], prefixUntil, plan, false);
    },
    [executeManualStep, navigate, plan],
  );

  const applyManualPlanToTimeline = useCallback(async () => {
    if (!manualStepData?.derived_plan) return;
    const nextPlan = clonePlan(manualStepData.derived_plan);
    navigate('timeline');
    await simulateWithPlan(nextPlan);
  }, [manualStepData?.derived_plan, navigate, simulateWithPlan]);

  return (
    <WorkspaceContext.Provider
      value={{
        route,
        navigate,
        theme,
        toggleTheme,
        backendOk,
        backendChecking,
        apiBaseUrl,
        abilitiesIndexed,
        cpuCount,
        defaultWorkers,
        refreshBackend,
        samples,
        charDbJson,
        charDbFilename,
        setCharDbFile,
        savedTeams,
        activeTeamId,
        selectSavedTeam,
        renameSavedTeam,
        deleteSavedTeam,
        session,
        rawLogText,
        activeSampleFile,
        loadingSession,
        simulating,
        reconciling,
        errorBanner,
        clearError: () => setErrorBanner(null),
        plan,
        baselinePlan,
        simResult,
        optimizeResult,
        preOptimizeAxis,
        setOptimizeResult,
        capturePreOptimizeAxis,
        reconcileReport,
        sensitivityReport,
        activeTimeline,
        activeDamageByOwner,
        activeHitsByOwner,
        activeDamageByType,
        activeMemberSummaries,
        activeRemainingEnemies,
        activeMeta,
        loadLogFile,
        loadSampleLog,
        loadDemoSession,
        runReconcile,
        simulateWithPlan,
        resetPlanToBaseline,
        applyPlanLock,
        adoptOptimizedPlan,
        runSensitivityCheck,
        exportTimeline,
        manualStepData,
        manualDecisions,
        manualPrefixSeq,
        manualBusy,
        manualUseRng,
        manualSeed,
        setManualRngConfig,
        startManualBattle,
        submitManualDecision,
        undoManualDecision,
        resetManualBattle,
        autoFinishManualBattle,
        jumpToManualFromAction,
        applyManualPlanToTimeline,
      }}
    >
      {children}
    </WorkspaceContext.Provider>
  );
};

export function useWorkspace(): WorkspaceContextValue {
  const ctx = useContext(WorkspaceContext);
  if (!ctx) throw new Error('useWorkspace must be used inside WorkspaceProvider');
  return ctx;
}
