/**
 * Main-thread Promise client for running `hsr_wasm` inside a dedicated Web Worker
 * (zero-backend pure-static browser / Bilibili Toy mode).
 */

import type { ManualDecision, ManualStepResponse, SimulateResponse } from '../types';
import type { WorkerRequest, WorkerResponse } from './simWorker';

type DistributiveOmit<T, K extends PropertyKey> = T extends unknown ? Omit<T, K> : never;
type WorkerCallPayload = DistributiveOmit<WorkerRequest, 'id'>;

export interface WasmEngineStats {
  status: string;
  mode: 'wasm';
  abilities_indexed: number;
  loaded_chunks: string[];
  undo_depth: number;
}

export async function probeStaticWasmAvailable(dataBaseUrl = './data'): Promise<boolean> {
  try {
    const clean = dataBaseUrl.replace(/\/+$/, '');
    const res = await fetch(`${clean}/manifest.json`, { method: 'GET', cache: 'no-cache' });
    if (!res.ok) return false;
    const data = (await res.json()) as { schema_version?: number };
    return data.schema_version === 1;
  } catch {
    return false;
  }
}

export class WasmEngineClient {
  private worker: Worker | null = null;
  private nextId = 1;
  private pending = new Map<number, { resolve: (v: unknown) => void; reject: (e: Error) => void }>();

  private ensureWorker(): Worker {
    if (!this.worker) {
      this.worker = new Worker(new URL('./simWorker.ts', import.meta.url), { type: 'module' });
      this.worker.onmessage = (ev: MessageEvent<WorkerResponse>) => {
        const msg = ev.data;
        const entry = this.pending.get(msg.id);
        if (!entry) return;
        this.pending.delete(msg.id);
        if (msg.ok) entry.resolve(msg.data);
        else entry.reject(new Error(msg.error));
      };
      this.worker.onerror = (ev) => {
        const err = new Error(ev.message || 'WASM Worker crashed');
        for (const { reject } of this.pending.values()) reject(err);
        this.pending.clear();
      };
    }
    return this.worker;
  }

  private call<T>(req: WorkerCallPayload): Promise<T> {
    const worker = this.ensureWorker();
    const id = this.nextId++;
    return new Promise<T>((resolve, reject) => {
      this.pending.set(id, {
        resolve: resolve as (v: unknown) => void,
        reject,
      });
      worker.postMessage({ ...req, id } as WorkerRequest);
    });
  }

  init(dataBaseUrl = './data', wasmJsUrl = './wasm/hsr_wasm.js'): Promise<WasmEngineStats> {
    const resolvedData =
      typeof window !== 'undefined' ? new URL(dataBaseUrl, window.location.href).href : dataBaseUrl;
    const resolvedWasm =
      typeof window !== 'undefined' ? new URL(wasmJsUrl, window.location.href).href : wasmJsUrl;
    return this.call<WasmEngineStats>({
      type: 'init',
      dataBaseUrl: resolvedData,
      wasmJsUrl: resolvedWasm,
    });
  }

  stats(): Promise<WasmEngineStats> {
    return this.call<WasmEngineStats>({ type: 'stats' });
  }

  simulate(payload: Record<string, unknown>): Promise<SimulateResponse> {
    return this.call<SimulateResponse>({ type: 'simulate', payload });
  }

  manualStart(payload: Record<string, unknown>): Promise<ManualStepResponse & { undo_depth: number }> {
    return this.call<ManualStepResponse & { undo_depth: number }>({ type: 'manual_start', payload });
  }

  manualStep(
    decision: ManualDecision | { kind: 'auto_finish' },
  ): Promise<ManualStepResponse & { undo_depth: number }> {
    return this.call<ManualStepResponse & { undo_depth: number }>({
      type: 'manual_step',
      decision: decision as unknown as Record<string, unknown>,
    });
  }

  manualUndo(steps = 1): Promise<ManualStepResponse & { undo_depth: number }> {
    return this.call<ManualStepResponse & { undo_depth: number }>({ type: 'manual_undo', steps });
  }

  dispose(): void {
    if (this.worker) {
      this.worker.terminate();
      this.worker = null;
    }
    this.pending.clear();
  }
}

let sharedClient: WasmEngineClient | null = null;

export function getSharedWasmClient(): WasmEngineClient {
  if (!sharedClient) {
    sharedClient = new WasmEngineClient();
  }
  return sharedClient;
}
