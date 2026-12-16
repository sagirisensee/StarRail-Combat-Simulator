import type {
  ActionAllySnapshot,
  ActionBattleState,
  ActionEnergyChange,
  ActionEnemySnapshot,
  ChallengeMode,
  CharacterCard,
  CharacterDbMatch,
  MemberPlan,
  RotationPlan,
  TargetScope,
  TimelineAction,
  UltAnchor,
  VisibleStatusBadge,
  WorkspaceSession,
} from '../types';
import {
  SERVANT_NAMES,
  challengeModeLabel,
  defaultScoringModeForChallenge,
  elementLabel,
  lookupAvatar,
  lookupLightCone,
  lookupMazeBuff,
  lookupRelicSet,
  lookupSkill,
  lookupStage,
  lookupStatus,
  pathLabel,
  scoringModeLabel,
} from './dict';

const ELEMENT_ELEM_KEY: Record<string, string> = {
  Physical: 'PhysicalAddedRatio',
  Fire: 'FireAddedRatio',
  Ice: 'IceAddedRatio',
  Thunder: 'ThunderAddedRatio',
  Lightning: 'ThunderAddedRatio',
  Wind: 'WindAddedRatio',
  Quantum: 'QuantumAddedRatio',
  Imaginary: 'ImaginaryAddedRatio',
};

const ROTATION_PRESETS: Record<string, string> = {
  skill: 'E',
  basic: 'A',
  'skill-every-2': 'EA',
  'skill-every-3': 'EAA',
  'basic-every-2': 'AE',
  'basic-every-3': 'AEA',
};

function cycleOfAv(av: number): number {
  return av <= 150.0 + 1e-9 ? 0 : 1 + Math.floor((av - 150.0) / 100.0);
}

function bestRotationForSequence(seq: string[]): string {
  if (!seq.length) return 'skill-every-3';
  let bestName = 'skill';
  let bestMismatch = 1e9;
  for (const [presetName, cycleStr] of Object.entries(ROTATION_PRESETS)) {
    let mismatches = 0;
    for (let i = 0; i < seq.length; i += 1) {
      const expected = cycleStr[i % cycleStr.length] === 'E' ? 'skill' : 'basic';
      if (seq[i] !== expected) mismatches += 1;
    }
    if (mismatches < bestMismatch) {
      bestMismatch = mismatches;
      bestName = presetName;
    }
  }
  return bestName;
}

function hasCompletePreBattlePanel(pb: Record<string, unknown> | undefined): boolean {
  if (!pb || typeof pb !== 'object') return false;
  const ps = pb.panel_stats as Record<string, unknown> | undefined;
  return Boolean(
    ps &&
      typeof ps === 'object' &&
      ps.BaseHP !== undefined &&
      ps.BaseAttack !== undefined &&
      ps.Speed !== undefined,
  );
}

const SLOT_NAMES: Record<number, string> = {
  1: '头部',
  2: '手部',
  3: '躯干',
  4: '脚部',
  5: '位面球',
  6: '连结绳',
};

const HOYOLAB_PROP_META: Record<number, { name: string; isPct: boolean }> = {
  1: { name: '生命值', isPct: false },
  2: { name: '攻击力', isPct: false },
  3: { name: '防御力', isPct: false },
  4: { name: '速度', isPct: false },
  5: { name: '暴击率', isPct: true },
  6: { name: '暴击伤害', isPct: true },
  7: { name: '治疗量加成', isPct: true },
  9: { name: '能量恢复效率', isPct: true },
  10: { name: '效果命中', isPct: true },
  11: { name: '效果抵抗', isPct: true },
  12: { name: '物理属性伤害提高', isPct: true },
  14: { name: '火属性伤害提高', isPct: true },
  16: { name: '冰属性伤害提高', isPct: true },
  18: { name: '雷属性伤害提高', isPct: true },
  20: { name: '风属性伤害提高', isPct: true },
  22: { name: '量子属性伤害提高', isPct: true },
  24: { name: '虚数属性伤害提高', isPct: true },
  27: { name: '生命值', isPct: false },
  29: { name: '攻击力', isPct: false },
  31: { name: '防御力', isPct: false },
  32: { name: '生命值%', isPct: true },
  33: { name: '攻击力%', isPct: true },
  34: { name: '防御力%', isPct: true },
  51: { name: '速度', isPct: false },
  52: { name: '暴击率', isPct: true },
  53: { name: '暴击伤害', isPct: true },
  54: { name: '治疗量加成', isPct: true },
  55: { name: '能量恢复效率', isPct: true },
  56: { name: '效果命中', isPct: true },
  57: { name: '效果抵抗', isPct: true },
  58: { name: '击破特攻', isPct: true },
  59: { name: '击破特攻', isPct: true },
};

const FREESR_SUB_AFFIX: Record<number, { name: string; base: number; step: number; isPct: boolean }> = {
  1: { name: '生命值', base: 33.87, step: 4.23375, isPct: false },
  2: { name: '攻击力', base: 16.935, step: 2.116875, isPct: false },
  3: { name: '防御力', base: 16.935, step: 2.116875, isPct: false },
  4: { name: '生命值%', base: 0.03456, step: 0.00432, isPct: true },
  5: { name: '攻击力%', base: 0.03456, step: 0.00432, isPct: true },
  6: { name: '防御力%', base: 0.0432, step: 0.0054, isPct: true },
  7: { name: '速度', base: 2.0, step: 0.3, isPct: false },
  8: { name: '暴击率', base: 0.02592, step: 0.00324, isPct: true },
  9: { name: '暴击伤害', base: 0.05184, step: 0.00648, isPct: true },
  10: { name: '效果命中', base: 0.03456, step: 0.00432, isPct: true },
  11: { name: '效果抵抗', base: 0.03456, step: 0.00432, isPct: true },
  12: { name: '击破特攻', base: 0.05184, step: 0.00648, isPct: true },
};

const FREESR_MAIN_AFFIX: Record<number, Record<number, { name: string; base: number; step: number; isPct: boolean }>> = {
  1: { 1: { name: '生命值', base: 112.896, step: 39.5136, isPct: false } },
  2: { 1: { name: '攻击力', base: 56.448, step: 19.7568, isPct: false } },
  3: {
    1: { name: '生命值%', base: 0.06912, step: 0.024192, isPct: true },
    2: { name: '攻击力%', base: 0.06912, step: 0.024192, isPct: true },
    3: { name: '防御力%', base: 0.0864, step: 0.03024, isPct: true },
    4: { name: '暴击率', base: 0.05184, step: 0.018144, isPct: true },
    5: { name: '暴击伤害', base: 0.10368, step: 0.036288, isPct: true },
    6: { name: '治疗量加成', base: 0.055296, step: 0.019354, isPct: true },
    7: { name: '效果命中', base: 0.06912, step: 0.024192, isPct: true },
  },
  4: {
    1: { name: '生命值%', base: 0.06912, step: 0.024192, isPct: true },
    2: { name: '攻击力%', base: 0.06912, step: 0.024192, isPct: true },
    3: { name: '防御力%', base: 0.0864, step: 0.03024, isPct: true },
    4: { name: '速度', base: 4.032, step: 1.4, isPct: false },
  },
  5: {
    1: { name: '生命值%', base: 0.06912, step: 0.024192, isPct: true },
    2: { name: '攻击力%', base: 0.06912, step: 0.024192, isPct: true },
    3: { name: '防御力%', base: 0.0864, step: 0.03024, isPct: true },
    4: { name: '物理增伤', base: 0.062208, step: 0.021773, isPct: true },
    5: { name: '火伤提高', base: 0.062208, step: 0.021773, isPct: true },
    6: { name: '冰伤提高', base: 0.062208, step: 0.021773, isPct: true },
    7: { name: '雷伤提高', base: 0.062208, step: 0.021773, isPct: true },
    8: { name: '风伤提高', base: 0.062208, step: 0.021773, isPct: true },
    9: { name: '量子增伤', base: 0.062208, step: 0.021773, isPct: true },
    10: { name: '虚数增伤', base: 0.062208, step: 0.021773, isPct: true },
  },
  6: {
    1: { name: '击破特攻', base: 0.10368, step: 0.036288, isPct: true },
    2: { name: '能量恢复效率', base: 0.031104, step: 0.010886, isPct: true },
    3: { name: '生命值%', base: 0.06912, step: 0.024192, isPct: true },
    4: { name: '攻击力%', base: 0.06912, step: 0.024192, isPct: true },
    5: { name: '防御力%', base: 0.0864, step: 0.03024, isPct: true },
  },
};

function parseHoYoLabValue(raw: unknown): { val: number; isPct: boolean } {
  const s = String(raw ?? '0').trim();
  const isPct = s.includes('%');
  const num = Number(s.replace(/[^0-9.-]/g, '') || 0);
  return { val: isPct ? num / 100 : num, isPct };
}

function matchHoYoLabCharacterDb(
  uid: number,
  charDbJson: Record<string, unknown>,
): CharacterDbMatch | null {
  const dataObj = charDbJson.data as Record<string, unknown> | undefined;
  const list = Array.isArray(charDbJson.avatar_list)
    ? (charDbJson.avatar_list as Array<Record<string, unknown>>)
    : dataObj && Array.isArray(dataObj.avatar_list)
      ? (dataObj.avatar_list as Array<Record<string, unknown>>)
      : null;
  if (!list) return null;

  const found = list.find((a) => Number(a.id ?? a.avatar_id ?? 0) === uid);
  if (!found) return null;

  const rawRelics: Array<Record<string, unknown>> = [
    ...(Array.isArray(found.relics) ? (found.relics as Array<Record<string, unknown>>) : []),
    ...(Array.isArray(found.ornaments) ? (found.ornaments as Array<Record<string, unknown>>) : []),
  ];
  const relics = rawRelics.map((r) => {
    const slot = Number(r.pos ?? 0);
    const mp = (r.main_property ?? {}) as Record<string, unknown>;
    const mType = Number(mp.property_type ?? 0);
    const mMeta = HOYOLAB_PROP_META[mType];
    const mParsed = parseHoYoLabValue(mp.value);
    const props = Array.isArray(r.properties) ? (r.properties as Array<Record<string, unknown>>) : [];
    const sub_affixes = props.map((p) => {
      const pType = Number(p.property_type ?? 0);
      const pMeta = HOYOLAB_PROP_META[pType];
      const pParsed = parseHoYoLabValue(p.value);
      return {
        name: pMeta?.name ?? `词条#${pType}`,
        value: pParsed.val,
        is_pct: pMeta?.isPct ?? pParsed.isPct,
        count: Number(p.times ?? 1),
      };
    });
    return {
      slot,
      slot_name: SLOT_NAMES[slot] ?? `部位${slot}`,
      set_id: Number(r.id ?? 0),
      set_name: String(r.name ?? ''),
      level: Number(r.level ?? 15),
      main_affix_name: mMeta?.name ?? `主词条#${mType}`,
      main_affix_val: mParsed.val,
      is_main_pct: mMeta?.isPct ?? mParsed.isPct,
      sub_affixes,
    };
  });

  return {
    profile_name: 'HoYoLAB',
    relics,
    sources: {},
    substat_summary: null,
  };
}

function matchFreeSrCharacterDb(
  uid: number,
  charDbJson: Record<string, unknown>,
): CharacterDbMatch | null {
  if (!Array.isArray(charDbJson.relics)) return null;
  const equipped = (charDbJson.relics as Array<Record<string, unknown>>).filter(
    (r) => Number(r.equip_avatar ?? 0) === uid,
  );
  if (!equipped.length) return null;

  const relics = equipped
    .map((r) => {
      const relicId = Number(r.relic_id ?? 0);
      const slot = relicId > 0 ? relicId % 10 : Number(r.slot ?? 0);
      const setId = Number(r.relic_set_id ?? (relicId > 0 ? Math.floor((relicId % 10000) / 10) : 0));
      const level = Number(r.level ?? 15);
      const mainId = Number(r.main_affix_id ?? 1);
      const mMeta = FREESR_MAIN_AFFIX[slot]?.[mainId];
      const mainVal = mMeta ? mMeta.base + mMeta.step * level : 0;

      const rawSubs = Array.isArray(r.sub_affixes)
        ? (r.sub_affixes as Array<Record<string, unknown>>)
        : [];
      const sub_affixes = rawSubs.map((s) => {
        const sid = Number(s.sub_affix_id ?? 0);
        const count = Number(s.count ?? 1);
        const step = Number(s.step ?? 0);
        const meta = FREESR_SUB_AFFIX[sid];
        return {
          name: meta?.name ?? `词条#${sid}`,
          value: meta ? meta.base * count + meta.step * step : 0,
          is_pct: meta?.isPct ?? false,
          count,
        };
      });

      return {
        slot,
        slot_name: SLOT_NAMES[slot] ?? `部位${slot}`,
        set_id: setId,
        set_name: lookupRelicSet(setId)?.name || `套装 ${setId}`,
        level,
        main_affix_name: mMeta?.name ?? `主词条#${mainId}`,
        main_affix_val: mainVal,
        is_main_pct: mMeta?.isPct ?? false,
        sub_affixes,
      };
    })
    .sort((a, b) => a.slot - b.slot);

  return {
    profile_name: 'FreeSR',
    relics,
    sources: {},
    substat_summary: null,
  };
}

function matchExportCharacterDb(
  pb: Record<string, unknown>,
  charDbJson: Record<string, unknown> | null,
): CharacterDbMatch | null {
  if (!charDbJson) return null;
  const uid = Number(pb.uid ?? pb.avatar_id ?? 0);
  if (!uid) return null;

  if (!Array.isArray(charDbJson.characters)) {
    return matchHoYoLabCharacterDb(uid, charDbJson) ?? matchFreeSrCharacterDb(uid, charDbJson);
  }

  const lcId = Number(pb.light_cone_id ?? 0);
  const rank = Number(pb.rank ?? 0);
  const candidates = (charDbJson.characters as Array<Record<string, unknown>>).filter(
    (c) => Number(c.avatar_id ?? 0) === uid,
  );
  if (!candidates.length) return null;

  const scored = candidates
    .map((c) => {
      let score = 0;
      const lc = c.light_cone as Record<string, unknown> | undefined;
      if (lcId && lc && Number(lc.item_id ?? 0) === lcId) score += 100;
      const eStr = String(c.eidolon ?? '');
      const eNum = Number(eStr.replace(/[^0-9]/g, '') || 0);
      if (eNum === rank) score += 20;
      return { c, score };
    })
    .sort((a, b) => b.score - a.score);

  const best = scored[0]?.c;
  if (!best) return null;

  const details = Array.isArray(best.relic_details)
    ? (best.relic_details as Array<Record<string, unknown>>)
    : [];
  const relics = details.map((r) => {
    const mainRaw = String(r.main_affix ?? '');
    const [mainName, mainValStr] = mainRaw.split('+').map((s) => s.trim());
    const isPct = mainValStr ? mainValStr.includes('%') : false;
    const numericVal = Number((mainValStr || '0').replace(/[^0-9.-]/g, '') || 0);
    return {
      slot: Number(r.slot ?? 0),
      slot_name: String(r.slot_name ?? ''),
      set_id: 0,
      set_name: String(r.set_name ?? ''),
      level: 15,
      main_affix_name: mainName || mainRaw,
      main_affix_val: isPct ? numericVal / 100 : numericVal,
      is_main_pct: isPct,
      sub_affixes: Array.isArray(r.sub_affixes)
        ? (r.sub_affixes as CharacterDbMatch['relics'][number]['sub_affixes'])
        : [],
    };
  });

  const rollStats = best.substat_roll_stats as Record<string, unknown> | undefined;
  return {
    profile_name: String(best.name ?? `UID_${uid}`),
    relics,
    sources: {},
    substat_summary: rollStats
      ? {
          total_rolls: Number(rollStats.total_rolls ?? 0),
          low_rolls: Number(rollStats.low_rolls ?? 0),
          mid_rolls: Number(rollStats.mid_rolls ?? 0),
          high_rolls: Number(rollStats.high_rolls ?? 0),
          quality_score: Number(rollStats.overall_quality_pct ?? 0),
          by_stat: {},
        }
      : null,
  };
}

function buildCharacterCard(
  pb: Record<string, unknown>,
  slotIdx: number,
  charDbJson: Record<string, unknown> | null,
): CharacterCard {
  const uid = Number(pb.uid ?? pb.avatar_id ?? 0);
  const avMeta = lookupAvatar(uid);
  const name = String(pb.name ?? avMeta?.name ?? `UID_${uid}`).trim();
  const element = avMeta?.element ?? 'Physical';
  const path = avMeta?.path ?? 'Warrior';
  const rarity = avMeta?.rarity ?? 5;

  const ps = (pb.panel_stats as Record<string, unknown>) ?? {};
  const baseHp = Number(ps.BaseHP ?? 0);
  const totHp = Number(ps.MaxHP ?? pb.max_hp ?? baseHp);
  const baseAtk = Number(ps.BaseAttack ?? 0);
  const totAtk = Number(ps.Attack ?? pb.attack ?? baseAtk);
  const baseDef = Number(ps.BaseDefence ?? 0);
  const totDef = Number(ps.Defence ?? pb.defence ?? baseDef);
  const baseSpd = Number(ps.BaseSpeed ?? 100);
  const totSpd = Number(ps.Speed ?? pb.speed ?? baseSpd);

  const elemKey = ELEMENT_ELEM_KEY[element] ?? '';
  const elemDmgBoost = elemKey ? Number(ps[elemKey] ?? 0) : 0;
  const allDmgBoost = Number(ps.AllDamageTypeAddedRatio ?? 0);

  const lcIdRaw = Number(pb.light_cone_id ?? 0);
  const lcId = lcIdRaw > 0 ? lcIdRaw : null;
  const lcMeta = lcId ? lookupLightCone(lcId) : null;

  const relicSetsRaw = Array.isArray(pb.relic_sets)
    ? (pb.relic_sets as Array<Record<string, unknown>>)
    : [];
  const relicSets = relicSetsRaw
    .filter((rs) => Number(rs.set_id ?? 0) > 0 && Number(rs.count ?? 0) >= 2)
    .map((rs) => {
      const sid = Number(rs.set_id);
      return {
        id: sid,
        name: lookupRelicSet(sid)?.name ?? `套装#${sid}`,
        count: Number(rs.count) >= 4 ? 4 : 2,
      };
    });

  return {
    uid,
    slot: Number(pb.slot ?? slotIdx),
    name,
    element,
    element_cn: elementLabel(element),
    path,
    path_cn: pathLabel(path),
    rarity,
    level: Number(pb.level ?? 80),
    promotion: Number(pb.promotion ?? 6),
    eidolon: Number(pb.rank ?? 0),
    enhanced: Number(pb.enhanced_id ?? 0) > 0,
    max_energy: Number(ps.MaxSP ?? pb.max_sp ?? 120),
    initial_energy: Number(ps.CurrentSP ?? pb.initial_sp ?? 0),
    aggro: Number(ps.AggroBase ?? 100),
    light_cone: lcId
      ? {
          id: lcId,
          name: lcMeta?.name ?? `光锥#${lcId}`,
          rank: Number(pb.light_cone_rank ?? 1),
          level: Number(pb.light_cone_level ?? 80),
          path: lcMeta?.path ?? '',
          rarity: lcMeta?.rarity ?? 5,
        }
      : null,
    relic_sets: relicSets,
    stats: {
      hp: {
        total: Math.round(totHp * 100) / 100,
        base: Math.round(baseHp * 100) / 100,
        bonus: Math.round((totHp - baseHp) * 100) / 100,
      },
      atk: {
        total: Math.round(totAtk * 100) / 100,
        base: Math.round(baseAtk * 100) / 100,
        bonus: Math.round((totAtk - baseAtk) * 100) / 100,
      },
      def: {
        total: Math.round(totDef * 100) / 100,
        base: Math.round(baseDef * 100) / 100,
        bonus: Math.round((totDef - baseDef) * 100) / 100,
      },
      spd: {
        total: Math.round(totSpd * 1000) / 1000,
        base: Math.round(baseSpd * 100) / 100,
        bonus: Math.round((totSpd - baseSpd) * 1000) / 1000,
      },
      crit_rate: Number(ps.CriticalChance ?? pb.crit_rate ?? 0.05),
      crit_dmg: Number(ps.CriticalDamage ?? pb.crit_dmg ?? 0.5),
      break_effect: Number(ps.BreakDamageAddedRatio ?? pb.break_effect ?? 0),
      err: Number(ps.SPRatio ?? pb.energy_regen_rate ?? 1),
      ehr: Number(ps.StatusProbability ?? pb.effect_hit_rate ?? 0),
      res: Number(ps.StatusResistance ?? pb.effect_res ?? 0),
      outgoing_healing: Number(ps.HealRatio ?? pb.outgoing_healing ?? 0),
      elation: Number(ps.ElationDamageAddedRatio ?? pb.elation ?? 0),
      dmg_boost: Math.round((allDmgBoost + elemDmgBoost) * 1e6) / 1e6,
      elem_dmg_boost: Math.round(elemDmgBoost * 1e6) / 1e6,
    },
    db_match: matchExportCharacterDb(pb, charDbJson),
  };
}

export function parseV2LogOffline(
  logText: string,
  filename = 'uploaded.jsonl',
  charDbJson: Record<string, unknown> | null = null,
): WorkspaceSession {
  if (!logText || !logText.trim()) {
    throw new Error('上传的日志文件内容为空。');
  }

  const avatarNames: Record<number, string> = {};
  const enemyNames: Record<number, string> = {};
  const enhancedMap: Record<number, number> = {};
  const lcIdMap: Record<number, number> = {};
  const lcRankMap: Record<number, number> = {};
  let preBattleTeam: Array<Record<string, unknown>> = [];
  const mazeBuffIds: number[] = [];
  let stageId = 0;
  let maxCycles = 0;
  let maxWaves = 1;
  let battleStarted = false;
  let curAv = 0;
  let curCycle = 0;
  let curWave = 1;
  let waveStartAv = 0;
  const waveAvs: number[] = [];
  let curTurnOwnerTeam = '';
  let curTurnOwnerUid: number | null = null;
  let sproutCnt = 0;
  const techniqueUsers: string[] = [];
  let battleEndDmg: number | null = null;
  let battleEndAv: number | null = null;
  let battleEndCycle: number | null = null;

  const timeline: TimelineAction[] = [];
  const actionIdxByAid = new Map<number, number>();
  const turnCounterByActor: Record<string, number> = {};
  const ultCounterByActor: Record<string, number> = {};
  const observedTurnTokens: Record<string, string[]> = {};
  const observedTurnTargets: Record<string, Record<string, string>> = {};
  const observedUltTargets: Record<string, Record<string, string>> = {};
  const observedUltDelays: Record<string, Record<string, UltAnchor>> = {};
  const damageByOwner: Record<string, number> = {};
  const damageByType: Record<string, number> = {};
  let totalPlayerDamage = 0;

  interface V2AllyState {
    name: string;
    avatar_id: number;
    element: string;
    current_hp: number;
    max_hp: number;
    shield: number;
    energy: number;
    max_energy: number;
    uses_special_sp: boolean;
    ult_threshold: number;
    last_special_cost: number;
    buffs: Record<string, VisibleStatusBadge>;
  }
  interface V2EnemyState {
    name: string;
    is_boss: boolean;
    current_hp: number;
    max_hp: number;
    current_toughness: number;
    max_toughness: number;
    buffs: Record<string, VisibleStatusBadge>;
  }
  interface UltReadyMarker {
    turnSeq: number;
    operableSeq: number;
    wave: number;
    av: number;
    spentAv?: number;
  }
  interface TurnTrackerItem {
    actor: string;
    action: number;
    wave: number;
    av: number;
    turnEnded: boolean;
    isExtra: boolean;
  }
  interface UltTrackerItem {
    actor: string;
    action: number;
    wave: number;
    av: number;
  }
  type OperableTrackerItem =
    | ({ kind: 'turn' } & TurnTrackerItem)
    | ({ kind: 'ult' } & UltTrackerItem);

  const allyOrder: number[] = [];
  const allyStates: Record<number, V2AllyState> = {};
  const enemyStates: Record<number, V2EnemyState> = {};
  const lastSpRaw: Record<number, number> = {};
  const pendingUltCost: Record<number, number> = {};
  let allyTurnSeq = 0;
  let allyOperableSeq = 0;
  const ultReadySince: Record<number, UltReadyMarker> = {};
  const pendingUltReadySince: Record<number, UltReadyMarker> = {};
  let curPlayerTurnActor: string | null = null;
  let curPlayerTurnActed = false;
  let lastAllyTurn: TurnTrackerItem | null = null;
  let lastAllyUlt: UltTrackerItem | null = null;
  let lastOperableAlly: OperableTrackerItem | null = null;
  let waveHadOperable = false;
  let openActionIdx: number | null = null;
  let openActionEnBefore: Record<number, number> = {};

  const initAllyStateFromPb = (pb: Record<string, unknown>) => {
    const uid = Number(pb.uid ?? pb.avatar_id ?? 0);
    if (!uid) return;
    const prevSt = allyStates[uid];
    const ps = (pb.panel_stats && typeof pb.panel_stats === 'object' ? pb.panel_stats : {}) as Record<string, unknown>;
    const ex = (pb.extra_stats && typeof pb.extra_stats === 'object' ? pb.extra_stats : {}) as Record<string, unknown>;
    const avMeta = lookupAvatar(uid);
    const nm = String(pb.name ?? prevSt?.name ?? avMeta?.name ?? `UID_${uid}`).trim();
    const maxHp = Number(ex.MaxHP ?? pb.max_hp ?? ps.MaxHP ?? prevSt?.max_hp ?? 1);
    const curHp = Number(ex.CurrentHP ?? pb.max_hp ?? ps.CurrentHP ?? prevSt?.current_hp ?? maxHp);

    const hasPsNormalSp = ps.MaxSP !== undefined && ps.MaxSP !== null && Number(ps.MaxSP) > 0;
    const rawSpecialMax =
      ps.MaxSpecialSP !== undefined && ps.MaxSpecialSP !== null
        ? ps.MaxSpecialSP
        : ex.MaxSpecialSP !== undefined && ex.MaxSpecialSP !== null
          ? ex.MaxSpecialSP
          : pb.max_special_sp;
    const psMaxSpecial = Number(rawSpecialMax ?? 0);
    const usesSpecialSp = Boolean(
      (!hasPsNormalSp && psMaxSpecial > 0) || (!hasPsNormalSp && prevSt?.uses_special_sp),
    );

    let maxEn: number;
    let curEn: number;
    if (usesSpecialSp) {
      maxEn = Number(
        (psMaxSpecial > 0 ? psMaxSpecial : undefined) ??
          pb.max_sp ??
          prevSt?.max_energy ??
          120,
      );
      if (pb.initial_sp !== undefined && pb.initial_sp !== null && Number(pb.initial_sp) > 0) {
        curEn = Number(pb.initial_sp);
      } else if (ex.CurrentSpecialSP !== undefined && ex.CurrentSpecialSP !== null) {
        curEn = Number(ex.CurrentSpecialSP);
      } else if (ps.CurrentSpecialSP !== undefined && ps.CurrentSpecialSP !== null) {
        curEn = Number(ps.CurrentSpecialSP);
      } else {
        curEn = prevSt?.energy ?? 0;
      }
    } else {
      const rawNormMax =
        pb.max_sp !== undefined && pb.max_sp !== null ? pb.max_sp : ps.MaxSP;
      maxEn = Number(
        rawNormMax !== undefined && rawNormMax !== null && Number(rawNormMax) > 0
          ? rawNormMax
          : prevSt?.max_energy ?? 120,
      );
      if (pb.initial_sp !== undefined && pb.initial_sp !== null) {
        curEn = Number(pb.initial_sp);
      } else if (ps.CurrentSP !== undefined && ps.CurrentSP !== null) {
        curEn = Number(ps.CurrentSP);
      } else {
        curEn = prevSt?.energy ?? 0;
      }
    }

    const shield = Number(ex.Shield ?? prevSt?.shield ?? 0);
    if (!allyOrder.includes(uid)) allyOrder.push(uid);
    const roundedMax = Math.round(maxEn * 10) / 10;
    const ultThresh =
      usesSpecialSp && prevSt?.ult_threshold !== undefined
        ? Math.min(prevSt.ult_threshold, roundedMax)
        : roundedMax;
    allyStates[uid] = {
      name: nm,
      avatar_id: uid,
      element: avMeta?.element ?? prevSt?.element ?? 'Physical',
      current_hp: Math.round(curHp * 10) / 10,
      max_hp: Math.round(Math.max(1, maxHp) * 10) / 10,
      shield: Math.round(shield * 10) / 10,
      energy: Math.round(curEn * 10) / 10,
      max_energy: roundedMax,
      uses_special_sp: usesSpecialSp,
      ult_threshold: Math.round(ultThresh * 10) / 10,
      last_special_cost: prevSt?.last_special_cost ?? 0,
      buffs: prevSt?.buffs ?? {},
    };
  };

  const snapshotV2State = (): ActionBattleState | null => {
    if (!allyOrder.length) return null;
    const allies: ActionAllySnapshot[] = [];
    for (const uid of allyOrder) {
      const st = allyStates[uid];
      if (!st) continue;
      const buffs = Object.values(st.buffs);
      allies.push({
        name: st.name,
        avatar_id: st.avatar_id,
        element: st.element,
        is_memosprite: false,
        master_name: null,
        alive: st.current_hp > 0,
        current_hp: Math.round(st.current_hp * 10) / 10,
        max_hp: Math.round(st.max_hp * 10) / 10,
        shield: Math.round(st.shield * 10) / 10,
        energy: Math.round(st.energy * 10) / 10,
        max_energy: Math.round(st.max_energy * 10) / 10,
        buff_count: buffs.length,
        buffs,
      });
    }
    const enemies: ActionEnemySnapshot[] = [];
    for (const est of Object.values(enemyStates)) {
      if (est.current_hp <= 0) continue;
      const ebuffs = Object.values(est.buffs);
      enemies.push({
        name: est.name,
        is_boss: est.is_boss,
        current_hp: Math.round(est.current_hp * 10) / 10,
        max_hp: Math.round(est.max_hp * 10) / 10,
        shield: 0,
        current_toughness: Math.round(est.current_toughness * 10) / 10,
        max_toughness: Math.round(est.max_toughness * 10) / 10,
        is_broken: est.max_toughness > 0 && est.current_toughness <= 0,
        buff_count: ebuffs.length,
        buffs: ebuffs,
      });
    }
    return { sp: null, max_sp: 5, allies, enemies };
  };

  const finalizeOpenAction = () => {
    if (openActionIdx === null || openActionIdx < 0 || openActionIdx >= timeline.length) {
      openActionIdx = null;
      openActionEnBefore = {};
      return;
    }
    const row = timeline[openActionIdx];
    const changes: ActionEnergyChange[] = [];
    const seenUids: number[] = [];
    if (row.actor_uid !== null && allyStates[row.actor_uid]) seenUids.push(row.actor_uid);
    for (const uid of allyOrder) {
      if (!seenUids.includes(uid)) seenUids.push(uid);
    }
    for (const uid of seenUids) {
      const st = allyStates[uid];
      if (!st) continue;
      const bVal = openActionEnBefore[uid] ?? st.energy;
      const aVal = st.energy;
      if (Math.abs(aVal - bVal) >= 0.05) {
        changes.push({
          actor: st.name,
          before: Math.round(bVal * 10) / 10,
          after: Math.round(aVal * 10) / 10,
          delta: Math.round((aVal - bVal) * 10) / 10,
        });
      }
    }
    row.energy_changes = changes;
    const snap = snapshotV2State();
    if (snap) row.state_after = snap;
    openActionIdx = null;
    openActionEnBefore = {};
  };

  const resolveAllyName = (uid: number | null): string => {
    if (uid == null) return '我方单位';
    if (avatarNames[uid]) return avatarNames[uid];
    const meta = lookupAvatar(uid);
    if (meta?.name) return meta.name;
    if (SERVANT_NAMES[uid]) return SERVANT_NAMES[uid];
    return `UID_${uid}`;
  };

  const resolveEntityName = (ref: unknown): string => {
    if (!ref || typeof ref !== 'object') return '';
    const r = ref as Record<string, unknown>;
    const rawName = String(r.name ?? '').trim();
    const uid = r.uid !== undefined && r.uid !== null ? Number(r.uid) : null;
    const team = String(r.team ?? '');
    if (team === 'Enemy' && uid !== null) return enemyNames[uid] ?? rawName;
    if (team === 'Player' && uid !== null) return resolveAllyName(uid) || rawName;
    return rawName || (uid !== null ? `UID_${uid}` : '');
  };

  const lines = logText.split(/\r?\n/);
  for (let i = 0; i < lines.length; i += 1) {
    const line = lines[i].trim();
    if (!line) continue;
    let rec: Record<string, unknown>;
    try {
      rec = JSON.parse(line) as Record<string, unknown>;
    } catch (err) {
      throw new Error(`第 ${i + 1} 行不是合法 JSONL 记录: ${(err as Error).message}`);
    }
    const ev = String(rec.event ?? '');
    const data = (rec.data && typeof rec.data === 'object' ? rec.data : {}) as Record<string, unknown>;

    if (ev === 'OnSetBattleLineup') {
      const enh = (data.enhanced_ids ?? {}) as Record<string, unknown>;
      for (const [k, v] of Object.entries(enh)) enhancedMap[Number(k)] = Number(v ?? 0);
      const lcs = (data.light_cone_ids ?? {}) as Record<string, unknown>;
      for (const [k, v] of Object.entries(lcs)) lcIdMap[Number(k)] = Number(v ?? 0);
      const lcr = (data.light_cone_ranks ?? {}) as Record<string, unknown>;
      for (const [k, v] of Object.entries(lcr)) lcRankMap[Number(k)] = Number(v ?? 1);
      for (const a of (data.avatars as Array<Record<string, unknown>>) ?? []) {
        if (a && a.id && a.name) avatarNames[Number(a.id)] = String(a.name).trim();
      }
      for (const mb of (data.maze_buff_ids as Array<unknown>) ?? []) {
        const mid = Number(mb ?? 0);
        if (mid && !mazeBuffIds.includes(mid)) mazeBuffIds.push(mid);
      }
      if (Array.isArray(data.team_pre_battle) && data.team_pre_battle.length) {
        preBattleTeam = (data.team_pre_battle as Array<Record<string, unknown>>).map((x) => ({ ...x }));
        for (const pbItem of preBattleTeam) initAllyStateFromPb(pbItem);
      }
    } else if (ev === 'OnBattleBegin') {
      battleStarted = true;
      stageId = Number(data.stage_id ?? stageId ?? 0);
      maxCycles = Number(data.max_cycles ?? maxCycles ?? 0);
      maxWaves = Number(data.max_waves ?? maxWaves ?? 1);
      const enh = (data.enhanced_ids ?? {}) as Record<string, unknown>;
      for (const [k, v] of Object.entries(enh)) enhancedMap[Number(k)] = Number(v ?? 0);
      for (const mb of (data.maze_buff_ids as Array<unknown>) ?? []) {
        const mid = Number(mb ?? 0);
        if (mid && !mazeBuffIds.includes(mid)) mazeBuffIds.push(mid);
      }
      if (!preBattleTeam.length && Array.isArray(data.pre_battle_team)) {
        preBattleTeam = (data.pre_battle_team as Array<Record<string, unknown>>).map((x) => ({ ...x }));
      }
      for (const pbItem of ((data.team as Array<Record<string, unknown>>) ?? preBattleTeam)) {
        if (pbItem && typeof pbItem === 'object') initAllyStateFromPb(pbItem);
      }
      for (const auidStr of Object.keys(allyStates)) {
        const auid = Number(auidStr);
        const ast = allyStates[auid];
        if (ast.ult_threshold > 0 && ast.energy >= ast.ult_threshold - 1e-3 && !ultReadySince[auid]) {
          ultReadySince[auid] = {
            turnSeq: allyTurnSeq,
            operableSeq: allyOperableSeq,
            wave: curWave,
            av: curAv,
          };
        }
      }
      for (const w0 of (data.wave0_enemies as Array<Record<string, unknown>>) ?? []) {
        if (w0 && w0.uid !== undefined && w0.uid !== null) {
          const euid = Number(w0.uid);
          const ename = String(w0.name ?? `敌人#${euid}`);
          enemyNames[euid] = ename;
          const bs = (w0.base_stats && typeof w0.base_stats === 'object' ? (w0.base_stats as Record<string, unknown>).properties : null) as Record<string, unknown> | null;
          const mHp = Number(bs?.MaxHP ?? bs?.CurrentHP ?? 1);
          const cHp = Number(bs?.CurrentHP ?? mHp);
          const mSt = Number(bs?.MaxStance ?? 0);
          const cSt = Number(bs?.CurrentStance ?? mSt);
          enemyStates[euid] = {
            name: ename,
            is_boss: Number(w0.slot ?? -1) === 0,
            current_hp: cHp,
            max_hp: Math.max(1, mHp),
            current_toughness: cSt,
            max_toughness: mSt,
            buffs: {},
          };
        }
      }
    } else if (ev === 'OnInitializeEnemy') {
      const en = (data.enemy && typeof data.enemy === 'object' ? data.enemy : data) as Record<string, unknown>;
      if (en.uid !== undefined && en.uid !== null) {
        const iu = Number(en.uid);
        const ename = String(en.name ?? `敌人#${iu}`);
        if (ename === '狂兽的胚芽' && !enemyNames[iu]) {
          sproutCnt += 1;
          enemyNames[iu] = `狂兽的胚芽${sproutCnt}`;
        } else {
          enemyNames[iu] = ename;
        }
        const bs = (en.base_stats && typeof en.base_stats === 'object' ? (en.base_stats as Record<string, unknown>).properties : null) as Record<string, unknown> | null;
        const mHp = Number(bs?.MaxHP ?? bs?.CurrentHP ?? 1);
        const cHp = Number(bs?.CurrentHP ?? mHp);
        const mSt = Number(bs?.MaxStance ?? 0);
        const cSt = Number(bs?.CurrentStance ?? mSt);
        const slotVal = data.slot ?? en.slot;
        enemyStates[iu] = {
          name: enemyNames[iu],
          is_boss: enemyStates[iu]?.is_boss || Number(slotVal ?? -1) === 0,
          current_hp: cHp,
          max_hp: Math.max(1, mHp),
          current_toughness: cSt,
          max_toughness: mSt,
          buffs: enemyStates[iu]?.buffs ?? {},
        };
      }
    } else if (ev === 'OnUpdateWave') {
      finalizeOpenAction();
      const newWave = Number(data.wave ?? curWave ?? 1);
      if (battleStarted && newWave > curWave) {
        waveAvs.push(Math.round(Math.max(0, curAv - waveStartAv) * 100) / 100);
        waveStartAv = curAv;
        for (const k of Object.keys(enemyStates)) delete enemyStates[Number(k)];
        waveHadOperable = false;
        curPlayerTurnActor = null;
        curPlayerTurnActed = false;
      }
      curWave = newWave;
    } else if (ev === 'OnTurnBegin') {
      battleStarted = true;
      curAv = Number(data.action_value ?? curAv ?? 0);
      curCycle = data.cycle !== undefined && data.cycle !== null ? Number(data.cycle) : cycleOfAv(curAv);
      curWave = Number(data.wave ?? curWave ?? 1);
      const owner = (data.turn_owner ?? {}) as Record<string, unknown>;
      curTurnOwnerTeam = String(owner.team ?? '');
      curTurnOwnerUid = owner.uid !== undefined && owner.uid !== null ? Number(owner.uid) : null;
      if (curTurnOwnerTeam === 'Player' && curTurnOwnerUid !== null && allyStates[curTurnOwnerUid]) {
        curPlayerTurnActor = resolveAllyName(curTurnOwnerUid);
        curPlayerTurnActed = false;
      } else {
        curPlayerTurnActor = null;
        curPlayerTurnActed = false;
      }
    } else if (ev === 'OnTurnEnd') {
      finalizeOpenAction();
      const owner = (data.turn_owner ?? {}) as Record<string, unknown>;
      const oteam = String(owner.team ?? '');
      const ouid = owner.uid;
      if (ouid !== undefined && ouid !== null) {
        const iu = Number(ouid);
        if (oteam === 'Player') {
          const endedName = resolveAllyName(iu);
          if (curPlayerTurnActor === endedName) {
            curPlayerTurnActor = null;
            curPlayerTurnActed = false;
          }
          if (lastAllyTurn && lastAllyTurn.actor === endedName) {
            lastAllyTurn.turnEnded = true;
          }
        }
        const target = oteam === 'Player' ? allyStates[iu] : enemyStates[iu];
        if (target) {
          const nextBuffs: Record<string, VisibleStatusBadge> = {};
          for (const [bname, binfo] of Object.entries(target.buffs)) {
            if (binfo.life_time !== null && binfo.life_time > 0) {
              const rem = binfo.life_time - 1;
              if (rem > 0) nextBuffs[bname] = { ...binfo, life_time: rem };
            } else {
              nextBuffs[bname] = binfo;
            }
          }
          target.buffs = nextBuffs;
        }
      }
    } else if (ev === 'OnModifierAdd' || ev === 'OnModifierStack') {
      const modName = String(data.modifier_name ?? '').trim();
      const stMeta = lookupStatus(modName);
      if (stMeta?.name) {
        const owner = (data.owner ?? {}) as Record<string, unknown>;
        const oteam = String(owner.team ?? '');
        const ouid = owner.uid;
        if (ouid !== undefined && ouid !== null) {
          const iu = Number(ouid);
          const target = oteam === 'Player' ? allyStates[iu] : enemyStates[iu];
          if (target) {
            const rawLife = Number(data.life ?? -1);
            const ltVal = rawLife > 0 ? rawLife : null;
            const layer = Math.max(1, Number(data.layer ?? 1));
            const casterRef = (data.caster ?? {}) as Record<string, unknown>;
            target.buffs[stMeta.name] = {
              id: modName,
              name: stMeta.name,
              type: stMeta.type ?? 'Other',
              layer,
              life_time: ltVal,
              caster: String(casterRef.name ?? ''),
            };
          }
        }
      }
    } else if (ev === 'OnStatChange' && battleStarted) {
      const entRef = (data.entity ?? {}) as Record<string, unknown>;
      const prop = (data.property ?? {}) as Record<string, unknown>;
      const ptype = String(prop.type ?? '');
      const pval = prop.value;
      if (pval === undefined || pval === null) continue;
      const fval = Number(pval);
      const eteam = String(entRef.team ?? '');
      const euidRaw = entRef.uid;
      if (euidRaw === undefined || euidRaw === null) continue;
      const euid = Number(euidRaw);
      if (eteam === 'Player' && allyStates[euid]) {
        const ast = allyStates[euid];
        if (ptype === 'CurrentHP') ast.current_hp = Math.max(0, fval);
        else if (ptype === 'MaxHP') ast.max_hp = Math.max(1, fval);
        else if (ptype === 'Shield') ast.shield = Math.max(0, fval);
        else if (ptype === 'CurrentSP' && !ast.uses_special_sp) {
          const maxEn = ast.max_energy || 0;
          if (fval < -1e-6) {
            const prevEn = ast.energy;
            if (pendingUltCost[euid] === undefined) pendingUltCost[euid] = prevEn;
            if (ultReadySince[euid]) {
              pendingUltReadySince[euid] = { ...ultReadySince[euid], spentAv: curAv };
              delete ultReadySince[euid];
            }
            ast.energy = Math.max(0, Math.min(maxEn, prevEn + fval));
            lastSpRaw[euid] = fval;
          } else if (Math.abs(fval) <= 1e-6) {
            lastSpRaw[euid] = 0;
          } else {
            const curEn = ast.energy;
            if (fval > curEn + 1e-6) {
              ast.energy = Math.max(0, Math.min(maxEn, fval));
              lastSpRaw[euid] = fval;
            } else if (Math.abs(fval - (lastSpRaw[euid] ?? -1)) <= 1e-6 && fval > 35.0) {
              // ignore duplicate high snapshot
            } else {
              ast.energy = Math.max(0, Math.min(maxEn, curEn + fval));
              lastSpRaw[euid] = fval;
            }
            const thresh = ast.ult_threshold || maxEn;
            if (thresh > 0 && ast.energy >= thresh - 1e-3 && !ultReadySince[euid]) {
              ultReadySince[euid] = {
                turnSeq: allyTurnSeq,
                operableSeq: allyOperableSeq,
                wave: curWave,
                av: curAv,
              };
            }
          }
        } else if (ptype === 'CurrentSpecialSP' && ast.uses_special_sp) {
          if (fval < -1e-6) {
            const prevEn = ast.energy;
            if (pendingUltCost[euid] === undefined) pendingUltCost[euid] = prevEn;
            if (ultReadySince[euid]) {
              pendingUltReadySince[euid] = { ...ultReadySince[euid], spentAv: curAv };
              delete ultReadySince[euid];
            }
            ast.energy = Math.max(0, prevEn + fval);
            ast.last_special_cost = Math.abs(fval);
          } else {
            ast.energy = Math.max(0, fval);
            const thresh = ast.ult_threshold || 0;
            if (thresh > 0 && ast.energy >= thresh - 1e-3 && !ultReadySince[euid]) {
              ultReadySince[euid] = {
                turnSeq: allyTurnSeq,
                operableSeq: allyOperableSeq,
                wave: curWave,
                av: curAv,
              };
            }
          }
        }
      } else if (eteam === 'Enemy' && enemyStates[euid]) {
        const est = enemyStates[euid];
        if (ptype === 'CurrentHP') est.current_hp = Math.max(0, fval);
        else if (ptype === 'MaxHP') est.max_hp = Math.max(1, fval);
        else if (ptype === 'CurrentStance' || ptype === 'Stance') est.current_toughness = Math.max(0, fval);
      }
    } else if (ev === 'OnUseSkill') {
      const skill = (data.skill ?? {}) as Record<string, unknown>;
      const skType = String(skill.type ?? 'Unknown');
      const skId = Number(skill.skill_config_id ?? 0);
      const avatar = (data.avatar ?? {}) as Record<string, unknown>;
      const caster = (data.caster ?? {}) as Record<string, unknown>;

      if (skType === 'Maze' || skType === 'MazeNormal' || !battleStarted) {
        if (avatar.team === 'Player' && avatar.uid !== undefined && avatar.uid !== null) {
          const tname = resolveAllyName(Number(avatar.uid));
          if (tname && !techniqueUsers.includes(tname)) techniqueUsers.push(tname);
        }
        continue;
      }
      if (skId <= 0 && !skill.name) continue;
      finalizeOpenAction();

      const isBattleEvent =
        caster.entity_type === 'BattleEvent' ||
        caster.entity_type === 'LevelEntity' ||
        avatar.team === 'Neutral';
      const isEnemy = avatar.team === 'Enemy' && !isBattleEvent;
      const isAha =
        isBattleEvent &&
        (String(skill.name ?? '').includes('阿哈') ||
          skType.includes('Elation') ||
          skId === 7000101 ||
          skId === 70001);
      const side = isBattleEvent ? 'system' : isEnemy ? 'enemy' : 'ally';
      const actorUid = avatar.uid !== undefined && avatar.uid !== null ? Number(avatar.uid) : null;
      const actor = isBattleEvent
        ? isAha
          ? '阿哈时刻'
          : String(caster.name ?? skill.name ?? '关卡机制')
        : isEnemy
          ? enemyNames[actorUid ?? -1] ?? `敌人#${actorUid}`
          : resolveAllyName(actorUid);

      const skDictEntry = lookupSkill(skId);
      const skName = String(skill.name ?? skDictEntry?.name ?? skType);

      const targetsOut: string[] = [];
      const selRef = data.selected_target && typeof data.selected_target === 'object'
        ? (data.selected_target as Record<string, unknown>)
        : null;
      const selTgt = resolveEntityName(selRef);
      if (selTgt) targetsOut.push(selTgt);
      const rawTargets = (data.targets as unknown[]) ?? [];
      const subTargets = (data.sub_targets as unknown[]) ?? [];
      const uniqueAllyUids = new Set<number>();
      const targetTeams = new Set<string>();
      if (selRef?.team) targetTeams.add(String(selRef.team));
      for (const t of [...rawTargets, ...subTargets]) {
        const tn = resolveEntityName(t);
        if (tn && !targetsOut.includes(tn)) targetsOut.push(tn);
        if (t && typeof t === 'object') {
          const tref = t as Record<string, unknown>;
          if (tref.team) targetTeams.add(String(tref.team));
          if (
            tref.team === 'Player' &&
            !tref.is_servant &&
            tref.entity_type !== 'Servant' &&
            tref.uid !== undefined &&
            tref.uid !== null
          ) {
            uniqueAllyUids.add(Number(tref.uid));
          }
        }
      }

      const skEff = skDictEntry?.effect ?? '';
      const skTag = skDictEntry?.tag ?? '';
      let targetScope: TargetScope = '';
      if (isAha || skEff === 'AoEAttack' || skTag === '群攻') {
        targetScope = 'all_enemies';
      } else if (skEff === 'Blast' || skTag === '扩散' || subTargets.length > 0) {
        targetScope = 'blast';
      } else if (skEff === 'Bounce' || skTag === '弹射') {
        targetScope = 'bounce';
      } else if (skEff === 'SingleAttack' || skTag === '单攻') {
        targetScope = 'single_enemy';
      } else if (targetTeams.size === 1 && targetTeams.has('Player')) {
        if (uniqueAllyUids.size >= 2) targetScope = 'all_allies';
        else if (selTgt && selTgt === actor && targetsOut.length <= 1) targetScope = 'self';
        else targetScope = 'single_ally';
      } else if (targetsOut.length > 0 && targetTeams.size === 1 && targetTeams.has('Enemy')) {
        targetScope = targetsOut.length >= 2 && selTgt ? 'blast' : 'single_enemy';
      }

      let isExplicitSingleAllyTarget = false;
      if (
        selRef &&
        selRef.team === 'Player' &&
        !selRef.is_servant &&
        selRef.entity_type !== 'Servant' &&
        selTgt &&
        selTgt !== actor &&
        uniqueAllyUids.size <= 1
      ) {
        const selUid = selRef.uid !== undefined && selRef.uid !== null ? Number(selRef.uid) : null;
        if (selUid === null || actorUid === null || selUid !== actorUid) {
          isExplicitSingleAllyTarget = true;
        }
      }

      const isUlt = skType === 'Ultra';
      const isServant = skType === 'Servant';
      const isFollowup = skType === 'Insert' || skType === 'Follow-Up';
      const isNaturalTurn = !isEnemy && !isBattleEvent && (skType === 'Normal' || skType === 'BPSkill') && curTurnOwnerTeam === 'Player';

      let turnIdxForActor: number | null = null;
      let ultIdxForActor: number | null = null;
      if (side === 'ally') {
        if (skType === 'Normal' || skType === 'BPSkill') {
          turnIdxForActor = (turnCounterByActor[actor] ?? 0) + 1;
          turnCounterByActor[actor] = turnIdxForActor;
          (observedTurnTokens[actor] ??= []).push(skType === 'BPSkill' ? 'skill' : 'basic');
          if (isExplicitSingleAllyTarget) {
            (observedTurnTargets[actor] ??= {})[String(turnIdxForActor)] = selTgt;
          }
          allyTurnSeq += 1;
          allyOperableSeq += 1;
          waveHadOperable = true;
          const isExtraTurn = !isNaturalTurn;
          if (curPlayerTurnActor === actor) curPlayerTurnActed = true;
          lastAllyTurn = {
            actor,
            action: turnIdxForActor,
            wave: curWave,
            av: curAv,
            turnEnded: isExtraTurn,
            isExtra: isExtraTurn,
          };
          lastOperableAlly = { kind: 'turn', ...lastAllyTurn };
        } else if (isUlt) {
          ultIdxForActor = (ultCounterByActor[actor] ?? 0) + 1;
          ultCounterByActor[actor] = ultIdxForActor;
          if (isExplicitSingleAllyTarget) {
            (observedUltTargets[actor] ??= {})[String(ultIdxForActor)] = selTgt;
          }

          let readyInfo: UltReadyMarker | undefined;
          if (actorUid !== null) {
            const pend = pendingUltReadySince[actorUid];
            delete pendingUltReadySince[actorUid];
            if (pend && Math.abs(curAv - (pend.spentAv ?? curAv)) <= 0.05) {
              readyInfo = pend;
            }
            const curR = ultReadySince[actorUid];
            delete ultReadySince[actorUid];
            if (!readyInfo && curR) readyInfo = curR;
          }

          const slotIndexByName: Record<string, number> = {};
          allyOrder.forEach((u, idx) => {
            if (allyStates[u]) slotIndexByName[allyStates[u].name] = idx;
          });

          if (readyInfo) {
            const crossedWave = curWave > readyInfo.wave;
            const elapsedTurns = allyTurnSeq - readyInfo.turnSeq;
            const elapsedOperable = allyOperableSeq - readyInfo.operableSeq;
            const elapsedAv = curAv - readyInfo.av;
            const reversedSlotUlt = Boolean(
              !crossedWave &&
                elapsedTurns === 0 &&
                elapsedOperable > 0 &&
                lastOperableAlly &&
                lastOperableAlly.kind === 'ult' &&
                lastOperableAlly.actor !== actor &&
                lastOperableAlly.wave === curWave &&
                Math.abs(curAv - lastOperableAlly.av) <= 0.08 &&
                (slotIndexByName[lastOperableAlly.actor] ?? 999) > (slotIndexByName[actor] ?? 999),
            );
            const heldToTurnBegin = Boolean(
              elapsedAv > 0.08 && curPlayerTurnActor !== null && !curPlayerTurnActed,
            );
            const wasHeld = crossedWave || elapsedTurns > 0 || reversedSlotUlt || heldToTurnBegin;
            if (wasHeld) {
              let inferredAnchor: UltAnchor | null = null;
              if (crossedWave && !waveHadOperable) {
                inferredAnchor = { window: 'wave_start', wave: curWave };
              } else if (curPlayerTurnActor !== null && !curPlayerTurnActed) {
                const nextT = (turnCounterByActor[curPlayerTurnActor] ?? 0) + 1;
                inferredAnchor = {
                  window: 'turn_begin',
                  actor: curPlayerTurnActor,
                  action: nextT,
                  ...(curWave > 1 ? { wave: curWave } : {}),
                };
              } else if (
                lastOperableAlly &&
                lastOperableAlly.kind === 'ult' &&
                lastOperableAlly.actor !== actor &&
                lastOperableAlly.wave === curWave &&
                Math.abs(curAv - lastOperableAlly.av) <= 0.08
              ) {
                inferredAnchor = {
                  window: 'after_ultimate',
                  actor: lastOperableAlly.actor,
                  action: lastOperableAlly.action,
                  ...(curWave > 1 ? { wave: curWave } : {}),
                };
              } else if (lastAllyTurn && (lastAllyTurn.wave === curWave || !crossedWave)) {
                const inTurn =
                  (curPlayerTurnActor === lastAllyTurn.actor && curPlayerTurnActed) || lastAllyTurn.isExtra;
                inferredAnchor = {
                  window: inTurn ? 'after_action' : 'turn_end',
                  actor: lastAllyTurn.actor,
                  action: lastAllyTurn.action,
                  ...(curWave > 1 ? { wave: curWave } : {}),
                };
              } else if (crossedWave) {
                if (lastAllyUlt && lastAllyUlt.actor !== actor && lastAllyUlt.wave === curWave) {
                  inferredAnchor = {
                    window: 'after_ultimate',
                    actor: lastAllyUlt.actor,
                    action: lastAllyUlt.action,
                    wave: curWave,
                  };
                } else {
                  inferredAnchor = { window: 'wave_start', wave: curWave };
                }
              }
              if (inferredAnchor) {
                (observedUltDelays[actor] ??= {})[String(ultIdxForActor)] = inferredAnchor;
              }
            }
          }

          allyOperableSeq += 1;
          waveHadOperable = true;
          lastAllyUlt = {
            actor,
            action: ultIdxForActor,
            wave: curWave,
            av: curAv,
          };
          lastOperableAlly = { kind: 'ult', ...lastAllyUlt };
          if (actorUid !== null && allyStates[actorUid]?.uses_special_sp) {
            const astU = allyStates[actorUid];
            if (astU.last_special_cost > 0) {
              astU.ult_threshold = Math.min(astU.ult_threshold, astU.last_special_cost);
            }
            if (astU.energy >= astU.ult_threshold - 1e-3) {
              ultReadySince[actorUid] = {
                turnSeq: allyTurnSeq,
                operableSeq: allyOperableSeq,
                wave: curWave,
                av: curAv,
              };
            }
          }
        }
      }

      const actionId = Number(data.action_id ?? 0);
      const entryIdx = timeline.length;
      const enBeforeSnap: Record<number, number> = {};
      for (const uid of allyOrder) {
        if (allyStates[uid]) enBeforeSnap[uid] = allyStates[uid].energy;
      }
      if (isUlt && actorUid !== null && pendingUltCost[actorUid] !== undefined) {
        enBeforeSnap[actorUid] = pendingUltCost[actorUid];
        delete pendingUltCost[actorUid];
      }

      timeline.push({
        seq: entryIdx + 1,
        av: Math.round(curAv * 100) / 100,
        cycle: curCycle,
        wave: curWave,
        side,
        actor,
        actor_uid: actorUid,
        is_enemy: isEnemy,
        is_ult: isUlt,
        is_aha: isAha,
        is_extra: !isNaturalTurn && side === 'ally' && (skType === 'Normal' || skType === 'BPSkill'),
        is_followup: isFollowup || isServant,
        operable: side === 'ally' && Boolean(turnIdxForActor || ultIdxForActor),
        action_type: skType,
        skill_id: skId,
        skill_name: skName,
        targets: targetsOut,
        target_scope: targetScope,
        damage: 0,
        damage_by_type: {},
        damage_by_target: {},
        turn_index_for_actor: turnIdxForActor,
        ult_index_for_actor: ultIdxForActor,
        sp_after: null,
        sp_delta: 0,
        energy_changes: [],
        heal_total: 0,
        shield_total: 0,
        state_after: null,
        note: isAha ? '阿哈时刻' : isServant ? '忆灵技' : '',
      });
      openActionIdx = entryIdx;
      openActionEnBefore = enBeforeSnap;
      if (actionId > 0 && !actionIdxByAid.has(actionId)) {
        actionIdxByAid.set(actionId, entryIdx);
      }
    } else if (ev === 'OnDamage' && battleStarted) {
      const attacker = (data.attacker ?? {}) as Record<string, unknown>;
      const atkDetail = (data.attacker_detail ?? {}) as Record<string, unknown>;
      const tgtRef = (data.target && typeof data.target === 'object' ? data.target : null) as Record<string, unknown> | null;
      const tgtName = resolveEntityName(tgtRef);
      if (tgtRef?.team === 'Enemy' && tgtRef.uid !== undefined && tgtRef.uid !== null && data.hp_final !== undefined) {
        const est = enemyStates[Number(tgtRef.uid)];
        if (est) est.current_hp = Math.max(0, Number(data.hp_final ?? 0));
      }
      const dmgEff = String(data.skill_effect ?? '');
      const aid = Number(data.action_id ?? 0);
      const idx = actionIdxByAid.get(aid);
      if (idx !== undefined && !timeline[idx].target_scope) {
        const effMap: Record<string, TargetScope> = {
          AoEAttack: 'all_enemies',
          Blast: 'blast',
          SingleAttack: 'single_enemy',
          Bounce: 'bounce',
        };
        if (effMap[dmgEff]) timeline[idx].target_scope = effMap[dmgEff];
      }

      const isFriendlyStageDmg = attacker.team === 'Neutral' && tgtRef?.team === 'Enemy';
      if (attacker.team !== 'Player' && !isFriendlyStageDmg) {
        if (idx !== undefined && tgtName && !timeline[idx].targets.includes(tgtName)) {
          timeline[idx].targets.push(tgtName);
        }
        continue;
      }
      const dmg = Math.max(0, Number(data.damage ?? 0));
      if (dmg <= 0) continue;
      totalPlayerDamage += dmg;
      const uidRaw = attacker.uid !== undefined && attacker.uid !== null ? Number(attacker.uid) : null;
      const ownerName =
        atkDetail.entity_type === 'BattleEvent' || atkDetail.entity_type === 'LevelEntity'
          ? '阿哈 / 关卡机制'
          : resolveAllyName(uidRaw);
      damageByOwner[ownerName] = Math.round(((damageByOwner[ownerName] ?? 0) + dmg) * 100) / 100;
      const dtype = String(data.type ?? 'Direct');
      damageByType[dtype] = Math.round(((damageByType[dtype] ?? 0) + dmg) * 100) / 100;

      if (idx !== undefined) {
        const row = timeline[idx];
        row.damage = Math.round((row.damage + dmg) * 100) / 100;
        row.damage_by_type[dtype] = Math.round(((row.damage_by_type[dtype] ?? 0) + dmg) * 100) / 100;
        if (tgtName) {
          row.damage_by_target ??= {};
          row.damage_by_target[tgtName] = Math.round(((row.damage_by_target[tgtName] ?? 0) + dmg) * 100) / 100;
          if (!row.targets.includes(tgtName)) row.targets.push(tgtName);
        }
      } else if (dtype === 'DoT') {
        const prev = timeline[timeline.length - 1];
        if (prev && prev.action_type === 'DoT' && Math.abs(prev.av - Math.round(curAv * 100) / 100) < 0.02 && prev.actor === ownerName) {
          prev.damage = Math.round((prev.damage + dmg) * 100) / 100;
          prev.damage_by_type[dtype] = Math.round(((prev.damage_by_type[dtype] ?? 0) + dmg) * 100) / 100;
          if (tgtName) {
            prev.damage_by_target ??= {};
            prev.damage_by_target[tgtName] = Math.round(((prev.damage_by_target[tgtName] ?? 0) + dmg) * 100) / 100;
            if (!prev.targets.includes(tgtName)) prev.targets.push(tgtName);
          }
        } else {
          timeline.push({
            seq: timeline.length + 1,
            av: Math.round(curAv * 100) / 100,
            cycle: curCycle,
            wave: curWave,
            side: 'ally',
            actor: ownerName,
            actor_uid: uidRaw,
            is_enemy: false,
            is_ult: false,
            is_aha: false,
            is_extra: false,
            is_followup: true,
            operable: false,
            action_type: 'DoT',
            skill_id: 0,
            skill_name: '持续伤害结算',
            targets: tgtName ? [tgtName] : [],
            target_scope: tgtName ? 'single_enemy' : '',
            damage: Math.round(dmg * 100) / 100,
            damage_by_type: { [dtype]: Math.round(dmg * 100) / 100 },
            damage_by_target: tgtName ? { [tgtName]: Math.round(dmg * 100) / 100 } : {},
            turn_index_for_actor: null,
            ult_index_for_actor: null,
            sp_after: null,
            sp_delta: 0,
            energy_changes: [],
            heal_total: 0,
            shield_total: 0,
            state_after: snapshotV2State(),
            note: 'DoT',
          });
        }
      }
    } else if (ev === 'OnBattleEnd') {
      finalizeOpenAction();
      if (!stageId && data.stage_id) {
        stageId = Number(data.stage_id);
      }
      battleEndDmg = Number(data.total_damage ?? 0);
      battleEndAv = Number(data.action_value ?? curAv);
      battleEndCycle = data.cycle !== undefined && data.cycle !== null ? Number(data.cycle) : cycleOfAv(battleEndAv);
    }
  }
  finalizeOpenAction();

  if (!preBattleTeam.length || !preBattleTeam.some((pb) => hasCompletePreBattlePanel(pb))) {
    throw new Error('该日志不是完整的 Veritas V2 格式（缺少 team_pre_battle 战前面板）。');
  }

  const enrichedPbTeam = preBattleTeam.map((pb) => {
    const item = { ...pb };
    const uid = Number(item.uid ?? item.avatar_id ?? 0);
    if (item.light_cone_id === undefined && lcIdMap[uid] !== undefined) item.light_cone_id = lcIdMap[uid];
    if (item.light_cone_rank === undefined && lcRankMap[uid] !== undefined) item.light_cone_rank = lcRankMap[uid];
    if (item.enhanced_id === undefined && enhancedMap[uid] !== undefined) item.enhanced_id = enhancedMap[uid];
    return item;
  });

  const characters = enrichedPbTeam.map((pb, idx) => buildCharacterCard(pb, idx, charDbJson));

  const memberPlans: MemberPlan[] = characters.map((ch) => {
    const toks = observedTurnTokens[ch.name] ?? [];
    const baseRot = bestRotationForSequence(toks);
    const cycleStr = ROTATION_PRESETS[baseRot];
    const sparseActions: Record<string, 'skill' | 'basic'> = {};
    toks.forEach((tok, idx0) => {
      const expected = cycleStr[idx0 % cycleStr.length] === 'E' ? 'skill' : 'basic';
      if (tok !== expected) sparseActions[String(idx0 + 1)] = tok === 'skill' ? 'skill' : 'basic';
    });
    const rawTurnTgts = observedTurnTargets[ch.name] ?? {};
    const rawUltTgts = observedUltTargets[ch.name] ?? {};
    const allAllyTgts = [...Object.values(rawTurnTgts), ...Object.values(rawUltTgts)];
    let defaultTgt: string | undefined;
    const sparseTurnTgts: Record<string, string> = {};
    const sparseUltTgts: Record<string, string> = {};
    if (allAllyTgts.length > 0) {
      const tgtCounts = new Map<string, number>();
      for (const t of allAllyTgts) tgtCounts.set(t, (tgtCounts.get(t) ?? 0) + 1);
      let bestTgt = allAllyTgts[0];
      let bestCnt = -1;
      for (const [tgt, cnt] of tgtCounts.entries()) {
        if (cnt > bestCnt) {
          bestCnt = cnt;
          bestTgt = tgt;
        }
      }
      defaultTgt = bestTgt;
      for (const [k, v] of Object.entries(rawTurnTgts)) {
        if (v !== defaultTgt) sparseTurnTgts[k] = v;
      }
      for (const [k, v] of Object.entries(rawUltTgts)) {
        if (v !== defaultTgt) sparseUltTgts[k] = v;
      }
    }
    const rawDelays = observedUltDelays[ch.name] ?? {};
    return {
      member: ch.name,
      rotation: baseRot,
      actions: Object.keys(sparseActions).length ? sparseActions : undefined,
      targets: Object.keys(sparseTurnTgts).length ? sparseTurnTgts : undefined,
      default_target: defaultTgt,
      ult_targets: Object.keys(sparseUltTgts).length ? sparseUltTgts : undefined,
      ult_delays: Object.keys(rawDelays).length ? rawDelays : undefined,
    };
  });
  const inferredPlan: RotationPlan = { aim: 'boss', members: memberPlans };

  const finalAv = battleEndAv !== null ? battleEndAv : curAv;
  const stageInfo = lookupStage(stageId);
  const stageName = stageInfo?.name ?? (stageId ? `关卡 ${stageId}` : '未知关卡');
  const challengeMode = (stageInfo?.mode as ChallengeMode | undefined) ?? 'Other';
  const scoringMode = defaultScoringModeForChallenge(challengeMode);
  const computedCycle =
    challengeMode === 'Peak'
      ? finalAv <= 300
        ? 0
        : Math.ceil((finalAv - 300) / 100)
      : cycleOfAv(finalAv);
  const finalCycle =
    battleEndCycle !== null && (battleEndCycle > 0 || computedCycle === 0)
      ? battleEndCycle
      : computedCycle;
  const finalWaveAv = Math.round(Math.max(0, finalAv - waveStartAv) * 100) / 100;
  const waveAvsOut = [...waveAvs, finalWaveAv];
  const finalTotalDmg = battleEndDmg !== null && battleEndDmg > 0 ? battleEndDmg : totalPlayerDamage;
  const mazeBuffNames = mazeBuffIds.map((bid) => lookupMazeBuff(bid)?.name ?? `Buff#${bid}`);

  return {
    meta: {
      filename,
      stage_id: stageId,
      stage_name: stageName,
      challenge_mode: challengeMode,
      challenge_mode_label: challengeModeLabel(challengeMode),
      scoring_mode: scoringMode,
      scoring_mode_label: scoringModeLabel(scoringMode),
      maze_buff_ids: mazeBuffIds,
      maze_buff_names: mazeBuffNames,
      wave_count: Math.max(maxWaves, waveAvsOut.length),
      max_cycles: maxCycles,
      final_av: Math.round(finalAv * 100) / 100,
      final_cycle: finalCycle,
      final_wave_av: finalWaveAv,
      wave_avs: waveAvsOut,
      total_damage: Math.round(finalTotalDmg * 100) / 100,
      dpav: Math.round((finalTotalDmg / Math.max(1, finalAv)) * 100) / 100,
      turn_count: timeline.filter((r) => r.turn_index_for_actor !== null).length,
      ult_count: timeline.filter((r) => r.is_ult).length,
      operable_count: timeline.filter((r) => Boolean(r.operable)).length,
      enemy_names: Array.from(new Set(Object.values(enemyNames))),
      technique_users: techniqueUsers,
    },
    pre_battle_team: enrichedPbTeam,
    characters,
    timeline,
    damage_by_owner: damageByOwner,
    damage_by_type: damageByType,
    inferred_plan: inferredPlan,
    source_kind: 'log',
  };
}
