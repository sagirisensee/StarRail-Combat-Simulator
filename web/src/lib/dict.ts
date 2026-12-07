import rawDict from '../generated/hsr-dict.json';
import type { ChallengeMode, ScoringMode, TargetScope, TimelineAction } from '../types';

interface HsrDict {
  avatars: Record<string, { name: string; element: string; path: string; rarity: number }>;
  light_cones: Record<string, { name: string; path: string; rarity: number }>;
  relic_sets: Record<string, { name: string }>;
  stages: Record<string, { name: string; mode?: string }>;
  monsters: Record<string, { name: string }>;
  skills: Record<string, { name: string; type?: string; effect?: string; tag?: string }>;
  statuses?: Record<string, { name: string; type?: string }>;
  maze_buffs: Record<string, { name: string }>;
}

export const CHALLENGE_MODE_LABELS: Record<ChallengeMode, string> = {
  MoC: '混沌回忆',
  Peak: '异相仲裁',
  AS: '末日幻影',
  PF: '虚构叙事',
  Other: '常规关卡',
};

export const SCORING_MODE_LABELS: Record<ScoringMode, string> = {
  moc_cycle: '混沌轮次优先',
  anomaly_av: '全局 AV 竞速',
  as_av: '末日极速 AV',
  pf_score: '虚构总伤积分',
};

export const SCORING_MODE_DESCRIPTIONS: Record<ScoringMode, string> = {
  moc_cycle: '换波重置轮次 AV：优先压低混沌累计轮次 (0T/1T) 与末波 AV，允许前波攒资源 / 波尾留大进下波爆发',
  anomaly_av: '换波不重置 AV：优先压低全局轮次与总 AV，兼顾总伤与战技消耗',
  as_av: '末日幻影纯 AV 竞速：总 AV 越低积分越高（不按 150/100 轮次阶梯截断）',
  pf_score: '虚构叙事积分优先：优先清空波次；预算内未清空时优先更高清怪进度与总伤害',
};

export function challengeModeLabel(mode?: string | null): string {
  const key = (mode || 'Other') as ChallengeMode;
  return CHALLENGE_MODE_LABELS[key] ?? CHALLENGE_MODE_LABELS.Other;
}

export function scoringModeLabel(mode?: string | null): string {
  const key = (mode || 'anomaly_av') as ScoringMode;
  return SCORING_MODE_LABELS[key] ?? SCORING_MODE_LABELS.anomaly_av;
}

export function defaultScoringModeForChallenge(mode?: string | null): ScoringMode {
  if (mode === 'MoC') return 'moc_cycle';
  if (mode === 'AS') return 'as_av';
  if (mode === 'PF') return 'pf_score';
  return 'anomaly_av';
}

const DICT = rawDict as HsrDict;

export const ELEMENT_CN: Record<string, string> = {
  Physical: '物理',
  Fire: '火',
  Ice: '冰',
  Thunder: '雷',
  Lightning: '雷',
  Wind: '风',
  Quantum: '量子',
  Imaginary: '虚数',
};

export const ELEMENT_COLOR: Record<string, string> = {
  Physical: 'var(--el-physical)',
  Fire: 'var(--el-fire)',
  Ice: 'var(--el-ice)',
  Thunder: 'var(--el-thunder)',
  Lightning: 'var(--el-thunder)',
  Wind: 'var(--el-wind)',
  Quantum: 'var(--el-quantum)',
  Imaginary: 'var(--el-imaginary)',
};

export const PATH_CN: Record<string, string> = {
  Warrior: '毁灭',
  Destruction: '毁灭',
  Rogue: '巡猎',
  Hunt: '巡猎',
  Mage: '智识',
  Erudition: '智识',
  Shaman: '同谐',
  Harmony: '同谐',
  Warlock: '虚无',
  Nihility: '虚无',
  Knight: '存护',
  Preservation: '存护',
  Priest: '丰饶',
  Abundance: '丰饶',
  Memory: '记忆',
  Remembrance: '记忆',
  Elation: '欢愉',
};

export const SERVANT_NAMES: Record<number, string> = {
  11402: '衣匠',
  11407: '死龙•玻吕刻斯',
  11409: '小伊卡',
  11413: '长夜',
  11415: '德谬歌',
  11512: '晴空乐手',
  18007: '迷迷',
};

export function lookupAvatar(uid: number | string) {
  return DICT.avatars[String(uid)] ?? null;
}

export function lookupLightCone(id: number | string | null | undefined) {
  if (!id) return null;
  return DICT.light_cones[String(id)] ?? null;
}

export function lookupRelicSet(id: number | string) {
  return DICT.relic_sets[String(id)] ?? null;
}

export function lookupStage(id: number | string) {
  return DICT.stages[String(id)] ?? null;
}

export function lookupMonster(id: number | string) {
  return DICT.monsters[String(id)] ?? null;
}

export function lookupSkill(id: number | string) {
  return DICT.skills[String(id)] ?? null;
}

export function lookupStatus(modifierName: string | null | undefined) {
  if (!modifierName || !DICT.statuses) return null;
  return DICT.statuses[String(modifierName)] ?? null;
}

export function lookupMazeBuff(id: number | string) {
  return DICT.maze_buffs[String(id)] ?? null;
}

export function elementColor(element?: string | null): string {
  if (!element) return 'var(--ax-brand)';
  return ELEMENT_COLOR[element] ?? 'var(--ax-brand)';
}

export function elementLabel(element?: string | null): string {
  if (!element) return '物理';
  return ELEMENT_CN[element] ?? element;
}

export function pathLabel(path?: string | null): string {
  if (!path) return '毁灭';
  return PATH_CN[path] ?? path;
}

export type SkillTypeTone =
  | 'basic'
  | 'skill'
  | 'ult'
  | 'assist'
  | 'servant'
  | 'followup'
  | 'elation'
  | 'talent'
  | 'enemy'
  | 'system';

export interface SkillTypeMeta {
  label: string;
  tone: SkillTypeTone;
}

export interface SkillTypeInput {
  skill_id?: number | null;
  skill_name?: string | null;
  action_type?: string | null;
  side?: 'ally' | 'enemy' | 'system';
  is_enemy?: boolean;
  is_ult?: boolean;
  is_aha?: boolean;
  is_followup?: boolean;
  note?: string | null;
}

function mapDictSkillType(dictType: string, lowActionType: string): SkillTypeMeta {
  switch (dictType) {
    case '普攻':
      return { label: '普攻', tone: 'basic' };
    case '战技':
      return { label: '战技', tone: 'skill' };
    case '终结技':
      return { label: '终结技', tone: 'ult' };
    case '助战技':
      return { label: '助战技', tone: 'assist' };
    case '忆灵技':
      return { label: '忆灵技', tone: 'servant' };
    case '忆灵天赋':
      return { label: '忆灵天赋', tone: 'servant' };
    case '欢愉技':
      return { label: '欢愉技', tone: 'elation' };
    case '秘技':
      return { label: '秘技', tone: 'talent' };
    case '天赋':
      if (
        lowActionType.includes('followup') ||
        lowActionType.includes('follow-up') ||
        lowActionType.includes('insert') ||
        lowActionType.includes('counter')
      ) {
        return { label: '追击', tone: 'followup' };
      }
      return { label: '天赋', tone: 'talent' };
    case '固有行迹':
      return { label: '行迹', tone: 'talent' };
    default:
      return { label: dictType, tone: 'talent' };
  }
}

/**
 * 解析行动节点对应的中文技能类型（战技/终结技/普攻/助战技/忆灵技等）。
 */
export function resolveSkillType(item: SkillTypeInput): SkillTypeMeta | null {
  const atype = String(item.action_type ?? '').trim();
  const low = atype.toLowerCase();
  const dictType = item.skill_id ? lookupSkill(item.skill_id)?.type?.trim() : undefined;

  if (item.is_enemy || item.side === 'enemy' || low === 'enemy') {
    return { label: item.is_ult ? '敌方终结技' : '敌方技', tone: 'enemy' };
  }

  if (item.is_aha) {
    return { label: dictType === '欢愉技' ? '欢愉技' : '阿哈时刻', tone: 'elation' };
  }

  if (item.side === 'system') {
    if (dictType) return mapDictSkillType(dictType, low);
    if (low.includes('elation') || low.includes('aha')) {
      return { label: '欢愉技', tone: 'elation' };
    }
    if (low.includes('support') || low.includes('assist')) {
      return { label: '助战技', tone: 'assist' };
    }
    return { label: '关卡技', tone: 'system' };
  }

  if (dictType) {
    return mapDictSkillType(dictType, low);
  }

  if (item.is_ult || low === 'ultra' || low.startsWith('ultimate') || atype.includes('终结技')) {
    return { label: '终结技', tone: 'ult' };
  }
  if (low.includes('support') || low.includes('assist') || atype.includes('助战')) {
    return { label: '助战技', tone: 'assist' };
  }
  if (low === 'bpskill' || low === 'skill' || low.includes('bpskill') || atype === '战技') {
    return { label: '战技', tone: 'skill' };
  }
  if (low === 'normal' || low === 'basic' || low === 'basicattack' || atype === '普攻') {
    return { label: '普攻', tone: 'basic' };
  }
  if (low.includes('elation') || atype.includes('欢愉')) {
    return { label: '欢愉技', tone: 'elation' };
  }
  if (low.includes('servant') || item.note === '忆灵技' || atype.includes('忆灵')) {
    return { label: '忆灵技', tone: 'servant' };
  }
  if (low === 'dot') {
    return { label: '持续伤害', tone: 'talent' };
  }
  if (
    low.includes('followup') ||
    low.includes('follow-up') ||
    low.includes('insert') ||
    low.includes('counter') ||
    atype.includes('追击') ||
    atype.includes('追加') ||
    item.is_followup
  ) {
    return { label: '追击', tone: 'followup' };
  }
  if (low.includes('maze') || atype.includes('秘技')) {
    return { label: '秘技', tone: 'talent' };
  }
  if (low.includes('talent') || atype.includes('天赋')) {
    return { label: '天赋', tone: 'talent' };
  }
  return null;
}

/**
 * 判断是否需要在技能名后附加类型徽标（若技能名本身即类型文案则去重隐藏）。
 */
export function shouldShowSkillTypeBadge(
  skillName: string | null | undefined,
  typeMeta: SkillTypeMeta | null,
): typeMeta is SkillTypeMeta {
  if (!typeMeta) return false;
  const sn = String(skillName ?? '').trim();
  if (!sn) return false;
  if (sn === typeMeta.label) return false;
  if (typeMeta.label === '追击' && sn === '追加攻击') return false;
  return true;
}

export interface FormattedActionTarget {
  scope: TargetScope;
  badgeText: string;
  shortLabel: string;
  primaryTarget: string | null;
  adjacentTargets: string[];
  isAoE: boolean;
  isAllyTarget: boolean;
  editable: boolean;
  tooltip: string;
}

const DAMAGE_TYPE_CN_MAP: Record<string, string> = {
  Basic: '普攻伤害',
  Skill: '战技伤害',
  Ultimate: '终结技伤害',
  Additional: '附加伤害',
  'Follow-Up': '追加攻击伤害',
  Servant: '忆灵伤害',
  True: '真实伤害',
  Break: '击破伤害',
  SuperBreak: '超击破伤害',
  DoT: '持续伤害',
  Elation: '欢愉伤害',
  Technique: '秘技伤害',
  Direct: '直接伤害',
};

export function formatDamageTypeCn(dtype: string): string {
  return DAMAGE_TYPE_CN_MAP[dtype] ?? dtype;
}

/**
 * 统一格式化行动目标标签：
 * - 全体目标 -> "全体"
 * - 扩散目标 -> "扩散 · 主目标"（附带相邻目标列表）
 * - 单点目标 -> "单点 · 目标"
 * - 自身 -> "自身"
 */
export function formatActionTarget(
  action: Pick<TimelineAction, 'skill_id' | 'targets' | 'target_scope' | 'is_aha' | 'actor' | 'side'>,
  teamNames: string[] = [],
): FormattedActionTarget {
  const tgts = (action.targets ?? []).filter((t) => Boolean(t && t.trim()));
  const skMeta = action.skill_id ? lookupSkill(action.skill_id) : null;
  const eff = skMeta?.effect ?? '';
  const tag = skMeta?.tag ?? '';
  const teamSet = new Set(teamNames);

  let scope: TargetScope = action.target_scope ?? '';
  if (!scope) {
    if (action.is_aha || eff === 'AoEAttack' || tag === '群攻') {
      scope = 'all_enemies';
    } else if (eff === 'Blast' || tag === '扩散') {
      scope = 'blast';
    } else if (eff === 'Bounce' || tag === '弹射') {
      scope = 'bounce';
    } else if (eff === 'SingleAttack' || tag === '单攻') {
      scope = 'single_enemy';
    } else if (tgts.includes('全队') || tgts.includes('全体') || tgts.includes('我方全体')) {
      scope = 'all_allies';
    } else if (tgts.length > 1 && tgts.every((t) => teamSet.has(t))) {
      scope = 'all_allies';
    } else if (tgts.length === 1 && teamSet.has(tgts[0])) {
      scope = tgts[0] === action.actor ? 'self' : 'single_ally';
    } else if (tgts.length === 1) {
      scope = 'single_enemy';
    } else if (tgts.length >= 2) {
      scope = eff === 'Support' || eff === 'Restore' || eff === 'Defence' ? 'all_allies' : 'blast';
    }
  }

  const rawPrimary = tgts[0] && tgts[0] !== '全队' && tgts[0] !== '全体' ? tgts[0] : null;
  const adjacent = tgts.slice(1).filter((t) => t && t !== rawPrimary);

  if (scope === 'all_enemies' || scope === 'all_allies') {
    return {
      scope,
      badgeText: '全体',
      shortLabel: '全体',
      primaryTarget: null,
      adjacentTargets: [],
      isAoE: true,
      isAllyTarget: scope === 'all_allies',
      editable: false,
      tooltip: tgts.length > 0 ? `全体（${tgts.join('、')}）` : '全体目标',
    };
  }
  if (scope === 'self') {
    return {
      scope,
      badgeText: '自身',
      shortLabel: '自身',
      primaryTarget: action.actor || rawPrimary,
      adjacentTargets: [],
      isAoE: false,
      isAllyTarget: true,
      editable: false,
      tooltip: `自身（${action.actor || rawPrimary || ''}）`,
    };
  }
  if (scope === 'blast') {
    const label = rawPrimary ? `扩散 · ${rawPrimary}` : '扩散';
    const adjNote = adjacent.length > 0 ? ` | 相邻：${adjacent.join('、')}` : '';
    return {
      scope,
      badgeText: label,
      shortLabel: '扩散',
      primaryTarget: rawPrimary,
      adjacentTargets: adjacent,
      isAoE: false,
      isAllyTarget: false,
      editable: true,
      tooltip: `${label}${adjNote}`,
    };
  }
  if (scope === 'bounce') {
    const label = rawPrimary ? `弹射 · ${rawPrimary}` : '弹射';
    return {
      scope,
      badgeText: label,
      shortLabel: '弹射',
      primaryTarget: rawPrimary,
      adjacentTargets: adjacent,
      isAoE: false,
      isAllyTarget: false,
      editable: false,
      tooltip: tgts.length > 0 ? `弹射命中：${tgts.join('、')}` : '随机弹射',
    };
  }
  if (scope === 'single_ally') {
    const label = rawPrimary ? `单点 · ${rawPrimary}` : '单点友方';
    return {
      scope,
      badgeText: label,
      shortLabel: '单点',
      primaryTarget: rawPrimary,
      adjacentTargets: [],
      isAoE: false,
      isAllyTarget: true,
      editable: true,
      tooltip: label,
    };
  }
  if (scope === 'single_enemy') {
    const label = rawPrimary ? `单点 · ${rawPrimary}` : '单点';
    return {
      scope,
      badgeText: label,
      shortLabel: '单点',
      primaryTarget: rawPrimary,
      adjacentTargets: [],
      isAoE: false,
      isAllyTarget: false,
      editable: true,
      tooltip: label,
    };
  }
  if (rawPrimary) {
    return {
      scope: '',
      badgeText: rawPrimary,
      shortLabel: '目标',
      primaryTarget: rawPrimary,
      adjacentTargets: adjacent,
      isAoE: false,
      isAllyTarget: teamSet.has(rawPrimary),
      editable: true,
      tooltip: tgts.join('、'),
    };
  }
  return {
    scope: '',
    badgeText: '自动目标',
    shortLabel: '自动',
    primaryTarget: null,
    adjacentTargets: [],
    isAoE: false,
    isAllyTarget: false,
    editable: false,
    tooltip: '自动判定目标',
  };
}

/**
 * 格式化导出文本使用的「技能名 [类型]」。
 */
export function formatSkillWithType(item: SkillTypeInput): string {
  const sn = String(item.skill_name ?? '').trim();
  const meta = resolveSkillType(item);
  const metaLabel = meta?.label ?? '';
  if (shouldShowSkillTypeBadge(sn, meta)) {
    return `${sn} [${meta.label}]`;
  }
  return sn || metaLabel;
}
