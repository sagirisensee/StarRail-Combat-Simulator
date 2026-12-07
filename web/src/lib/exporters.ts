import type { BasicReason, CharacterCard, LogMeta, RotationPlan, TimelineAction } from '../types';
import { formatSkillWithType, resolveSkillType } from './dict';

export interface ExportPayload {
  schema: string;
  meta: LogMeta;
  team: CharacterCard[];
  plan: RotationPlan | null;
  damage_by_owner: Record<string, number>;
  damage_by_type: Record<string, number>;
  reasons: BasicReason[];
  timeline: TimelineAction[];
}

export function buildClientExportPayload(params: {
  meta: LogMeta;
  team: CharacterCard[];
  plan: RotationPlan | null;
  damageByOwner: Record<string, number>;
  damageByType: Record<string, number>;
  reasons?: BasicReason[];
  timeline: TimelineAction[];
}): ExportPayload {
  return {
    schema: 'astral_axis_v1',
    meta: params.meta,
    team: params.team,
    plan: params.plan,
    damage_by_owner: params.damageByOwner,
    damage_by_type: params.damageByType,
    reasons: params.reasons ?? [],
    timeline: params.timeline,
  };
}

export function formatExportJson(payload: ExportPayload): string {
  return JSON.stringify(payload, null, 2);
}

export function formatExportMarkdown(payload: ExportPayload): string {
  const { meta, team, damage_by_owner, reasons, timeline, plan } = payload;
  const stageName = meta.stage_name || `关卡 ${meta.stage_id}`;
  const statusStr = meta.cleared === true ? '已通关' : meta.team_wiped ? '团灭' : '实录 / 截断';

  const lines: string[] = [
    `# 星穹排轴战报 · ${stageName}`,
    '',
    `- **关卡**: ${stageName} (\`${meta.stage_id}\`)`,
    `- **战果**: ${statusStr} · \`${meta.final_cycle}T\` · \`${meta.final_av.toFixed(2)} AV\``,
    `- **总伤害**: \`${Math.round(meta.total_damage).toLocaleString()}\` · **DPAV**: \`${meta.dpav.toFixed(1)}\``,
  ];

  if (meta.maze_buff_names?.length) {
    lines.push(`- **关卡增益**: ${meta.maze_buff_names.join(' / ')}`);
  }

  if (team.length) {
    lines.push('', '## 参战阵容', '', '| 号位 | 角色 | 星魂 | 光锥 | 遗器套装 | 速度 | 暴击 / 暴伤 |', '|---:|---|---:|---|---|---:|---:|');
    team.forEach((ch, idx) => {
      const lcStr = ch.light_cone ? `${ch.light_cone.name} (叠${ch.light_cone.rank})` : '-';
      const setsStr = ch.relic_sets.map((s) => `${s.name}×${s.count}`).join(' + ') || '-';
      lines.push(
        `| ${idx + 1} | ${ch.name} | ${ch.eidolon}魂 | ${lcStr} | ${setsStr} | ${ch.stats.spd.total.toFixed(1)} | ${(ch.stats.crit_rate * 100).toFixed(1)}% / ${(ch.stats.crit_dmg * 100).toFixed(1)}% |`,
      );
    });
  }

  const ownerEntries = Object.entries(damage_by_owner).sort((a, b) => b[1] - a[1]);
  if (ownerEntries.length) {
    const tot = Math.max(1, ownerEntries.reduce((acc, [, v]) => acc + v, 0));
    lines.push('', '## 伤害贡献', '');
    for (const [name, dmg] of ownerEntries) {
      lines.push(`- **${name}**: \`${Math.round(dmg).toLocaleString()}\` (${((dmg / tot) * 100).toFixed(1)}%)`);
    }
  }

  if (reasons.length) {
    lines.push('', '## 关键排轴操作说明', '');
    for (const r of reasons) {
      lines.push(`- **[${r.member}]** \`${r.key}=${r.value}\`: ${r.reason}`);
    }
  }

  lines.push('', '## 逐动行动轴', '');
  let curGroup = '';
  for (const item of timeline) {
    const grp = `${item.wave}-${item.cycle}`;
    if (grp !== curGroup) {
      curGroup = grp;
      lines.push(
        `### 第 ${item.wave} 波 · 第 ${item.cycle + 1} 轮 (${item.cycle}T)`,
        '',
        '| # | AV | 阵营 | 行动者 | 类型 | 技能/说明 | 目标 | 伤害 |',
        '|---:|---:|---|---|---|---|---|---:|',
      );
    }
    const side = item.is_enemy ? '敌方' : item.side === 'system' ? '机制' : '我方';
    const tgts = item.targets.join(', ') || '-';
    const dmgStr = item.damage > 0 ? Math.round(item.damage).toLocaleString() : '-';
    const typeMeta = resolveSkillType(item);
    const typeCol = typeMeta ? typeMeta.label : item.action_type;
    const baseSk = formatSkillWithType(item);
    const skDesc = item.note && item.note !== typeMeta?.label ? `${baseSk} (${item.note})` : baseSk;
    lines.push(`| ${item.seq} | ${item.av.toFixed(2)} | ${side} | ${item.actor} | ${typeCol} | ${skDesc} | ${tgts} | ${dmgStr} |`);
  }

  if (plan) {
    lines.push('', '## 声明式 RotationPlan', '', '```json', JSON.stringify(plan, null, 2), '```');
  }
  return lines.join('\n') + '\n';
}

function csvCell(val: string | number): string {
  const s = String(val);
  if (s.includes(',') || s.includes('"') || s.includes('\n')) {
    return `"${s.replace(/"/g, '""')}"`;
  }
  return s;
}

export function formatExportCsv(payload: ExportPayload): string {
  const rows: string[] = ['seq,av,cycle,wave,side,actor,action_type,skill_name,targets,damage,note'];
  for (const item of payload.timeline) {
    rows.push(
      [
        item.seq,
        item.av.toFixed(2),
        item.cycle,
        item.wave,
        item.side,
        csvCell(item.actor),
        csvCell(item.action_type),
        csvCell(item.skill_name),
        csvCell(item.targets.join(' / ')),
        item.damage.toFixed(2),
        csvCell(item.note || ''),
      ].join(','),
    );
  }
  return '\ufeff' + rows.join('\n') + '\n';
}

export function downloadTextFile(filename: string, content: string, mime = 'text/plain;charset=utf-8'): void {
  const blob = new Blob([content], { type: mime });
  const url = URL.createObjectURL(blob);
  const a = document.createElement('a');
  a.href = url;
  a.download = filename;
  document.body.appendChild(a);
  a.click();
  document.body.removeChild(a);
  URL.revokeObjectURL(url);
}
