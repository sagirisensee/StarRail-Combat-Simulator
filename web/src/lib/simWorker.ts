/// <reference lib="webworker" />

import { StaticDataLoader } from './staticDataLoader';

interface WasmBattleEngineLike {
  load_chunk(chunkId: string, jsonText: string): number;
  has_chunk(chunkId: string): boolean;
  stats_json(): string;
  simulate_json(requestJson: string): string;
  manual_start_json(requestJson: string): string;
  manual_step_json(decisionJson: string): string;
  manual_undo_json(steps: number): string;
}

interface WasmModuleLike {
  default: (moduleOrPath?: unknown) => Promise<unknown>;
  WasmBattleEngine: new () => WasmBattleEngineLike;
}

export type WorkerRequest =
  | { id: number; type: 'init'; dataBaseUrl?: string; wasmJsUrl?: string }
  | { id: number; type: 'stats' }
  | { id: number; type: 'simulate'; payload: Record<string, unknown> }
  | { id: number; type: 'manual_start'; payload: Record<string, unknown> }
  | { id: number; type: 'manual_step'; decision: Record<string, unknown> }
  | { id: number; type: 'manual_undo'; steps?: number };

export type WorkerResponse =
  | { id: number; ok: true; data: unknown }
  | { id: number; ok: false; error: string };

let engine: WasmBattleEngineLike | null = null;
let dataLoader: StaticDataLoader | null = null;

async function ensureInit(dataBaseUrl = './data', wasmJsUrl = './wasm/hsr_wasm.js'): Promise<void> {
  if (!dataLoader) {
    dataLoader = new StaticDataLoader(dataBaseUrl);
  }
  if (!engine) {
    // Runtime dynamic import avoids failing Vite builds before `scripts/build_wasm.ps1` generates ./wasm/hsr_wasm.js
    const dynamicImport = new Function('u', 'return import(u)') as (u: string) => Promise<WasmModuleLike>;
    const mod = await dynamicImport(wasmJsUrl);
    await mod.default();
    engine = new mod.WasmBattleEngine();
  }
}

function extractAvatarIds(payload: Record<string, unknown>): number[] {
  const raw = (payload.pre_battle_team ?? payload.team) as Array<Record<string, unknown>> | undefined;
  if (!Array.isArray(raw)) return [];
  return raw
    .map((m) => Number(m.avatar_id ?? m.id ?? 0))
    .filter((id) => Number.isFinite(id) && id > 0);
}

async function ensureBattleChunksLoaded(payload: Record<string, unknown>): Promise<void> {
  if (!engine || !dataLoader) {
    throw new Error('WASM worker not initialized');
  }
  const stageId = Number(payload.stage_id ?? 0);
  const avatarIds = extractAvatarIds(payload);
  const chunks = await dataLoader.resolveBattleChunks(avatarIds, stageId);
  for (const { key, entry } of chunks) {
    if (engine.has_chunk(key)) continue;
    const text = await dataLoader.fetchChunkText(key, entry);
    engine.load_chunk(key, text);
  }
}

self.onmessage = async (ev: MessageEvent<WorkerRequest>) => {
  const req = ev.data;
  try {
    switch (req.type) {
      case 'init': {
        await ensureInit(req.dataBaseUrl, req.wasmJsUrl);
        const stats = JSON.parse(engine!.stats_json());
        self.postMessage({ id: req.id, ok: true, data: stats } satisfies WorkerResponse);
        break;
      }
      case 'stats': {
        if (!engine) throw new Error('WASM worker not initialized');
        self.postMessage({ id: req.id, ok: true, data: JSON.parse(engine.stats_json()) } satisfies WorkerResponse);
        break;
      }
      case 'simulate': {
        await ensureInit();
        await ensureBattleChunksLoaded(req.payload);
        const raw = engine!.simulate_json(JSON.stringify(req.payload));
        self.postMessage({ id: req.id, ok: true, data: JSON.parse(raw) } satisfies WorkerResponse);
        break;
      }
      case 'manual_start': {
        await ensureInit();
        await ensureBattleChunksLoaded(req.payload);
        const raw = engine!.manual_start_json(JSON.stringify(req.payload));
        self.postMessage({ id: req.id, ok: true, data: JSON.parse(raw) } satisfies WorkerResponse);
        break;
      }
      case 'manual_step': {
        if (!engine) throw new Error('WASM worker not initialized');
        const raw = engine.manual_step_json(JSON.stringify(req.decision));
        self.postMessage({ id: req.id, ok: true, data: JSON.parse(raw) } satisfies WorkerResponse);
        break;
      }
      case 'manual_undo': {
        if (!engine) throw new Error('WASM worker not initialized');
        const raw = engine.manual_undo_json(req.steps ?? 1);
        self.postMessage({ id: req.id, ok: true, data: JSON.parse(raw) } satisfies WorkerResponse);
        break;
      }
    }
  } catch (err) {
    const msg = err instanceof Error ? err.message : String(err);
    self.postMessage({ id: req.id, ok: false, error: msg } satisfies WorkerResponse);
  }
};
