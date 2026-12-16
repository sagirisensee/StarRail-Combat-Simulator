import rawDict from '../generated/hsr-dict.json';

interface DictAvatar {
  name: string;
  element: string;
  path: string;
  rarity: number;
}

const BASE = (((import.meta as unknown as { env?: { BASE_URL?: string } }).env?.BASE_URL) || '/').replace(/\/?$/, '/');

const MEMOSPRITE_ICON_BY_NAME: Record<string, string> = {
  衣匠: '1402',
  '死龙•玻吕刻斯': '1407',
  死龙: '1407',
  小伊卡: '1409',
  长夜: '1413',
  德谬歌: '1415',
  迷迷: '8007',
};

function normName(s: string): string {
  return s.replace(/[•·★\s]/g, '').trim().toLowerCase();
}

const AVATAR_ID_BY_NAME: Record<string, string> = {};
const AVATAR_ID_BY_NORM: Record<string, string> = {};

const avatarsDict = (rawDict as { avatars?: Record<string, DictAvatar> }).avatars ?? {};
for (const [id, info] of Object.entries(avatarsDict)) {
  if (!info?.name) continue;
  if (!AVATAR_ID_BY_NAME[info.name]) {
    AVATAR_ID_BY_NAME[info.name] = id;
  }
  const n = normName(info.name);
  if (n && !AVATAR_ID_BY_NORM[n]) {
    AVATAR_ID_BY_NORM[n] = id;
  }
}

export function resolveAvatarUrl(name?: string | null, avatarId?: number | string | null): string | null {
  if (avatarId !== undefined && avatarId !== null && String(avatarId).trim() !== '' && Number(avatarId) > 0) {
    return `${BASE}assets/avatars/${avatarId}.webp`;
  }
  if (!name) return null;
  const trimmed = name.trim();
  const memoId = MEMOSPRITE_ICON_BY_NAME[trimmed];
  if (memoId) {
    return `${BASE}assets/memosprites/${memoId}.webp`;
  }
  const exactId = AVATAR_ID_BY_NAME[trimmed];
  if (exactId) {
    return `${BASE}assets/avatars/${exactId}.webp`;
  }
  const normId = AVATAR_ID_BY_NORM[normName(trimmed)];
  if (normId) {
    return `${BASE}assets/avatars/${normId}.webp`;
  }
  return null;
}

const ELEMENT_FILE_MAP: Record<string, string> = {
  fire: 'Fire',
  ice: 'Ice',
  imaginary: 'Imaginary',
  physical: 'Physical',
  quantum: 'Quantum',
  thunder: 'Thunder',
  lightning: 'Thunder',
  wind: 'Wind',
  火: 'Fire',
  冰: 'Ice',
  虚数: 'Imaginary',
  物理: 'Physical',
  量子: 'Quantum',
  雷: 'Thunder',
  风: 'Wind',
};

export function resolveElementIconUrl(element?: string | null): string | null {
  if (!element) return null;
  const key = ELEMENT_FILE_MAP[element.trim().toLowerCase()] ?? ELEMENT_FILE_MAP[element.trim()];
  return key ? `${BASE}assets/elements/${key}.png` : null;
}

const PATH_FILE_MAP: Record<string, string> = {
  warrior: 'Warrior',
  destruction: 'Warrior',
  毁灭: 'Warrior',
  rogue: 'Rogue',
  hunt: 'Rogue',
  巡猎: 'Rogue',
  mage: 'Mage',
  erudition: 'Mage',
  智识: 'Mage',
  shaman: 'Shaman',
  harmony: 'Shaman',
  同谐: 'Shaman',
  warlock: 'Warlock',
  nihility: 'Warlock',
  虚无: 'Warlock',
  knight: 'Knight',
  preservation: 'Knight',
  存护: 'Knight',
  priest: 'Priest',
  abundance: 'Priest',
  丰饶: 'Priest',
  memory: 'Memory',
  remembrance: 'Memory',
  记忆: 'Memory',
  elation: 'Elation',
  欢愉: 'Elation',
};

export function resolvePathIconUrl(path?: string | null): string | null {
  if (!path) return null;
  const key = PATH_FILE_MAP[path.trim().toLowerCase()] ?? PATH_FILE_MAP[path.trim()];
  return key ? `${BASE}assets/paths/${key}.png` : null;
}
