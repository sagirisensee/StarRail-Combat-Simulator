import type {
  CatalogResponse,
  HitSensitivityReport,
  ManualDecision,
  ManualStepResponse,
  OptimizeProgressEvent,
  OptimizeResult,
  ReconcileSummary,
  RotationPlan,
  SampleLogItem,
  SandboxSimulateResponse,
  ScoringMode,
  SimulateResponse,
  WorkspaceSession,
} from '../types';
import { getSharedWasmClient, probeStaticWasmAvailable } from './wasmEngine';

export const WASM_BASE_URL = 'wasm://local';

const API_URL_STORAGE_KEY = 'astral_axis_api_url';

export function getStoredApiUrl(): string {
  try {
    return localStorage.getItem(API_URL_STORAGE_KEY) || '';
  } catch {
    return '';
  }
}

export function setStoredApiUrl(url: string): void {
  try {
    const clean = url.trim().replace(/\/+$/, '');
    if (clean) localStorage.setItem(API_URL_STORAGE_KEY, clean);
    else localStorage.removeItem(API_URL_STORAGE_KEY);
  } catch {
    // ignore storage failures
  }
}

function resolveUrl(baseUrl: string, path: string): string {
  const cleanBase = baseUrl.trim().replace(/\/+$/, '');
  if (!cleanBase) return `.${path.startsWith('/') ? path : `/${path}`}`;
  return `${cleanBase}${path.startsWith('/') ? path : `/${path}`}`;
}

export async function probeBackendHealth(explicitBase?: string): Promise<{
  ok: boolean;
  baseUrl: string;
  abilitiesIndexed?: number;
  cpuCount?: number;
  defaultWorkers?: number;
}> {
  const candidates = explicitBase !== undefined
    ? [explicitBase]
    : Array.from(new Set([getStoredApiUrl(), '', 'http://127.0.0.1:8000', 'http://127.0.0.1:8765']));

  if (explicitBase !== WASM_BASE_URL) {
    for (const base of candidates) {
      if (base === WASM_BASE_URL) continue;
      try {
        const controller = new AbortController();
        const timer = setTimeout(() => controller.abort(), 1600);
        const url = resolveUrl(base, '/api/health');
        const res = await fetch(url, { signal: controller.signal });
        clearTimeout(timer);
        if (res.ok) {
          const data = (await res.json()) as {
            status?: string;
            abilities_indexed?: number;
            cpu_count?: number;
            default_workers?: number;
          };
          if (data.status === 'ok') {
            return {
              ok: true,
              baseUrl: base,
              abilitiesIndexed: data.abilities_indexed,
              cpuCount: data.cpu_count,
              defaultWorkers: data.default_workers,
            };
          }
        }
      } catch {
        // try next candidate
      }
    }
  }

  // Zero-backend static WASM fallback (e.g. Bilibili Toy / vite preview)
  if (explicitBase === undefined || explicitBase === '' || explicitBase === WASM_BASE_URL) {
    try {
      const hasStaticData = await probeStaticWasmAvailable('./data');
      if (hasStaticData) {
        const stats = await getSharedWasmClient().init('./data', './wasm/hsr_wasm.js');
        return {
          ok: true,
          baseUrl: WASM_BASE_URL,
          abilitiesIndexed: stats.abilities_indexed,
          cpuCount: 1,
          defaultWorkers: 1,
        };
      }
    } catch {
      // fall through to offline
    }
  }

  return { ok: false, baseUrl: explicitBase ?? (getStoredApiUrl() || 'http://127.0.0.1:8765') };
}

async function postJson<T>(baseUrl: string, path: string, body: unknown, signal?: AbortSignal): Promise<T> {
  const res = await fetch(resolveUrl(baseUrl, path), {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(body),
    signal,
  });
  if (!res.ok) {
    let msg = `HTTP ${res.status}`;
    try {
      const errJson = (await res.json()) as { detail?: string };
      if (errJson.detail) msg = errJson.detail;
    } catch {
      // keep status text
    }
    throw new Error(msg);
  }
  return (await res.json()) as T;
}

export async function fetchSamples(baseUrl: string): Promise<SampleLogItem[]> {
  const res = await fetch(resolveUrl(baseUrl, '/api/samples'));
  if (!res.ok) throw new Error(`获取样本失败 (${res.status})`);
  const data = (await res.json()) as { samples: SampleLogItem[] };
  return data.samples ?? [];
}

export async function fetchCatalog(baseUrl: string): Promise<CatalogResponse> {
  const res = await fetch(resolveUrl(baseUrl, '/api/catalog'));
  if (!res.ok) throw new Error(`获取光锥与遗器目录失败 (${res.status})`);
  return (await res.json()) as CatalogResponse;
}

export async function simulateSandboxOnServer(
  baseUrl: string,
  payload: {
    stage_id?: number;
    enemy_count: 1 | 3 | 5;
    enemy_level?: number;
    weakness_match?: boolean;
    enemy_res?: number;
    enemy_toughness?: number;
    always_broken?: boolean;
    ignore_elation_debt?: boolean;
    av_budget?: number;
    crit_mode?: 'expected' | 'always' | 'never';
    optimize?: boolean;
    pre_battle_team: Record<string, unknown>[];
    extra_maze_buff_ids?: number[];
    technique_users?: string[];
    team_leader?: string | null;
    plan?: RotationPlan;
  },
): Promise<SandboxSimulateResponse> {
  return postJson<SandboxSimulateResponse>(baseUrl, '/api/sandbox/simulate', payload);
}

export async function analyzeLogOnServer(
  baseUrl: string,
  payload: { sample_file?: string; log_text?: string; filename?: string; char_db_json?: Record<string, unknown> | null },
): Promise<WorkspaceSession> {
  return postJson<WorkspaceSession>(baseUrl, '/api/logs/analyze', payload);
}

export async function reconcileLogOnServer(
  baseUrl: string,
  payload: { sample_file?: string; log_text?: string; filename?: string },
): Promise<ReconcileSummary> {
  return postJson<ReconcileSummary>(baseUrl, '/api/logs/reconcile', payload);
}

export async function simulateOnServer(
  baseUrl: string,
  payload: {
    stage_id: number;
    pre_battle_team: Record<string, unknown>[];
    extra_maze_buff_ids?: number[];
    technique_users?: string[];
    entry_element?: string | null;
    entry_toughness?: number;
    team_leader?: string | null;
    enemy_retarget_overrides?: Record<string, string>;
    plan: RotationPlan;
    crit_mode?: string;
    seed?: number;
    av_budget?: number;
    max_cycles?: number | null;
  },
): Promise<SimulateResponse> {
  if (baseUrl === WASM_BASE_URL) {
    const client = getSharedWasmClient();
    await client.init('./data', './wasm/hsr_wasm.js');
    return client.simulate(payload as unknown as Record<string, unknown>);
  }
  return postJson<SimulateResponse>(baseUrl, '/api/simulate', payload);
}

export async function sensitivityOnServer(
  baseUrl: string,
  payload: {
    stage_id: number;
    pre_battle_team: Record<string, unknown>[];
    extra_maze_buff_ids?: number[];
    technique_users?: string[];
    entry_element?: string | null;
    entry_toughness?: number;
    team_leader?: string | null;
    plan: RotationPlan;
    max_hits?: number;
    mc_runs?: number;
    seed?: number;
  },
): Promise<HitSensitivityReport> {
  return postJson<HitSensitivityReport>(baseUrl, '/api/sensitivity', payload);
}

export async function stepManualOnServer(
  baseUrl: string,
  payload: {
    stage_id: number;
    pre_battle_team: Record<string, unknown>[];
    extra_maze_buff_ids?: number[];
    technique_users?: string[];
    entry_element?: string | null;
    entry_toughness?: number;
    team_leader?: string | null;
    enemy_retarget_overrides?: Record<string, string>;
    prefix_plan?: RotationPlan | null;
    prefix_until_seq?: number;
    decisions: ManualDecision[];
    auto_finish?: boolean;
    pause_ult_windows?: boolean;
    use_rng?: boolean;
    seed?: number;
    crit_mode?: string;
    av_budget?: number;
  },
): Promise<ManualStepResponse> {
  if (baseUrl === WASM_BASE_URL) {
    const client = getSharedWasmClient();
    await client.init('./data', './wasm/hsr_wasm.js');
    let resp = await client.manualStart(payload as unknown as Record<string, unknown>);
    for (const dec of payload.decisions ?? []) {
      if (resp.status === 'finished') break;
      resp = await client.manualStep(dec);
    }
    if (payload.auto_finish && resp.status !== 'finished') {
      resp = await client.manualStep({ kind: 'auto_finish' });
    }
    return resp;
  }
  return postJson<ManualStepResponse>(baseUrl, '/api/manual/step', payload);
}

export interface OptimizeSearchParams {
  workers?: number;
  policies?: string[];
  beam_seeds?: number;
  beam_width?: number;
  max_windows?: number;
  lanes?: number;
  explore_budget_per_lane?: number;
  refine_budget?: number;
  refine_top_k?: number;
  pair_budget?: number;
  pacing_budget?: number;
  max_action_idx?: number;
  max_ult_idx?: number;
}

export async function streamOptimizeOnServer(
  baseUrl: string,
  payload: Record<string, unknown> & {
    scoring_mode?: ScoringMode | 'auto';
    search_params?: OptimizeSearchParams;
  },
  handlers: {
    onProgress: (ev: OptimizeProgressEvent) => void;
    onResult: (res: OptimizeResult) => void;
    onError: (msg: string) => void;
  },
  signal?: AbortSignal,
): Promise<void> {
  const res = await fetch(resolveUrl(baseUrl, '/api/optimize'), {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(payload),
    signal,
  });
  if (!res.ok || !res.body) {
    let msg = `搜轴请求失败 (${res.status})`;
    try {
      const errJson = (await res.json()) as { detail?: string };
      if (errJson.detail) msg = errJson.detail;
    } catch {
      // ignore
    }
    throw new Error(msg);
  }

  const reader = res.body.getReader();
  const decoder = new TextDecoder('utf-8');
  let buffer = '';

  while (true) {
    const { done, value } = await reader.read();
    if (done) break;
    buffer += decoder.decode(value, { stream: true });
    const frames = buffer.split(/\r?\n\r?\n/);
    buffer = frames.pop() ?? '';

    for (const frame of frames) {
      if (!frame.trim()) continue;
      let eventName = 'message';
      const dataLines: string[] = [];
      for (const rawLine of frame.split(/\r?\n/)) {
        if (rawLine.startsWith('event:')) {
          eventName = rawLine.slice(6).trim();
        } else if (rawLine.startsWith('data:')) {
          dataLines.push(rawLine.slice(5).trim());
        }
      }
      if (!dataLines.length) continue;
      const rawJson = dataLines.join('\n');
      try {
        const parsed = JSON.parse(rawJson);
        if (eventName === 'progress') handlers.onProgress(parsed as OptimizeProgressEvent);
        else if (eventName === 'result') handlers.onResult(parsed as OptimizeResult);
        else if (eventName === 'error') handlers.onError(String((parsed as { detail?: string }).detail || '未知错误'));
      } catch {
        // ignore malformed chunk
      }
    }
  }
}
