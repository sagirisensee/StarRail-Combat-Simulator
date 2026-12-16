/**
 * Static web data chunk loader with IndexedDB caching keyed by FNV-1a content hash.
 *
 * Works both with relative `./data` paths (Bilibili Toy / static hosting) and external CDN URLs.
 */

export interface ChunkManifestEntry {
  path: string;
  bytes: number;
  hash: string;
}

export interface AvatarManifestEntry extends ChunkManifestEntry {
  element: string;
  path_name: string;
  servant_id?: number;
}

export interface StageManifestEntry extends ChunkManifestEntry {
  level: number;
  challenge_mode: string;
  waves: number;
}

export interface WebDataManifest {
  schema_version: number;
  generated_by: string;
  core: ChunkManifestEntry;
  equipment: ChunkManifestEntry;
  relics: ChunkManifestEntry;
  avatars: Record<string, AvatarManifestEntry>;
  stages: Record<string, StageManifestEntry>;
  totals: {
    chunks: number;
    total_bytes: number;
    avatar_chunks: number;
    avatar_bytes: number;
    stage_chunks: number;
    stage_bytes: number;
  };
}

const IDB_NAME = 'astral_axis_web_data_v1';
const IDB_STORE = 'chunks';

interface CachedChunkRecord {
  key: string;
  hash: string;
  text: string;
}

function openChunkDb(): Promise<IDBDatabase | null> {
  if (typeof indexedDB === 'undefined') return Promise.resolve(null);
  return new Promise((resolve) => {
    try {
      const req = indexedDB.open(IDB_NAME, 1);
      req.onupgradeneeded = () => {
        const db = req.result;
        if (!db.objectStoreNames.contains(IDB_STORE)) {
          db.createObjectStore(IDB_STORE, { keyPath: 'key' });
        }
      };
      req.onsuccess = () => resolve(req.result);
      req.onerror = () => resolve(null);
    } catch {
      resolve(null);
    }
  });
}

async function idbGet(db: IDBDatabase | null, key: string): Promise<CachedChunkRecord | null> {
  if (!db) return null;
  return new Promise((resolve) => {
    try {
      const tx = db.transaction(IDB_STORE, 'readonly');
      const req = tx.objectStore(IDB_STORE).get(key);
      req.onsuccess = () => resolve((req.result as CachedChunkRecord | undefined) ?? null);
      req.onerror = () => resolve(null);
    } catch {
      resolve(null);
    }
  });
}

async function idbPut(db: IDBDatabase | null, record: CachedChunkRecord): Promise<void> {
  if (!db) return;
  return new Promise((resolve) => {
    try {
      const tx = db.transaction(IDB_STORE, 'readwrite');
      tx.objectStore(IDB_STORE).put(record);
      tx.oncomplete = () => resolve();
      tx.onerror = () => resolve();
    } catch {
      resolve();
    }
  });
}

export class StaticDataLoader {
  private baseUrl: string;
  private manifest: WebDataManifest | null = null;
  private memCache = new Map<string, string>();
  private dbPromise: Promise<IDBDatabase | null> | null = null;

  constructor(baseUrl = './data') {
    this.baseUrl = baseUrl.replace(/\/+$/, '');
  }

  private getDb(): Promise<IDBDatabase | null> {
    if (!this.dbPromise) {
      this.dbPromise = openChunkDb();
    }
    return this.dbPromise;
  }

  async loadManifest(): Promise<WebDataManifest> {
    if (this.manifest) return this.manifest;
    const res = await fetch(`${this.baseUrl}/manifest.json`, { cache: 'no-cache' });
    if (!res.ok) {
      throw new Error(`Failed to fetch manifest.json (${res.status})`);
    }
    this.manifest = (await res.json()) as WebDataManifest;
    return this.manifest;
  }

  async fetchChunkText(chunkKey: string, entry: ChunkManifestEntry): Promise<string> {
    const memKey = `${chunkKey}@${entry.hash}`;
    const memHit = this.memCache.get(memKey);
    if (memHit !== undefined) return memHit;

    const db = await this.getDb();
    const cached = await idbGet(db, chunkKey);
    if (cached && cached.hash === entry.hash) {
      this.memCache.set(memKey, cached.text);
      return cached.text;
    }

    const url = `${this.baseUrl}/${entry.path.replace(/^\/+/, '')}`;
    const res = await fetch(url);
    if (!res.ok) {
      throw new Error(`Failed to fetch chunk ${chunkKey} from ${url} (${res.status})`);
    }
    const text = await res.text();
    this.memCache.set(memKey, text);
    await idbPut(db, { key: chunkKey, hash: entry.hash, text });
    return text;
  }

  /**
   * Resolve the ordered list of `(chunkKey, entry)` needed for a battle
   * (`core`, `equipment`, `relics`, each `avatar:<id>`, and `stage:<id>`).
   */
  async resolveBattleChunks(
    avatarIds: number[],
    stageId: number,
  ): Promise<Array<{ key: string; entry: ChunkManifestEntry }>> {
    const m = await this.loadManifest();
    const list: Array<{ key: string; entry: ChunkManifestEntry }> = [
      { key: 'core', entry: m.core },
      { key: 'equipment', entry: m.equipment },
      { key: 'relics', entry: m.relics },
    ];
    const seenAvatars = new Set<number>();
    for (const aid of avatarIds) {
      if (!aid || seenAvatars.has(aid)) continue;
      seenAvatars.add(aid);
      const entry = m.avatars[String(aid)];
      if (!entry) {
        throw new Error(`Avatar ${aid} not found in static web data manifest`);
      }
      list.push({ key: `avatar:${aid}`, entry });
    }
    const stageEntry = m.stages[String(stageId)];
    if (!stageEntry) {
      throw new Error(`Stage ${stageId} not found in static web data manifest`);
    }
    list.push({ key: `stage:${stageId}`, entry: stageEntry });
    return list;
  }
}
