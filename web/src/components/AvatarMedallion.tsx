import React from 'react';
import { elementColor } from '../lib/dict';

interface AvatarMedallionProps {
  name: string;
  element?: string;
  size?: number;
  eidolon?: number;
  square?: boolean;
  ultReady?: boolean;
  title?: string;
}

function shortMonogram(name: string): string {
  const clean = name.replace(/[•·★\s]/g, '').trim();
  if (!clean) return '?';
  if (clean.length <= 2) return clean;
  return clean.slice(0, 2);
}

export const AvatarMedallion: React.FC<AvatarMedallionProps> = ({
  name,
  element,
  size = 42,
  eidolon,
  square = false,
  ultReady = false,
  title,
}) => {
  const color = elementColor(element);
  const fontSize = Math.max(11, Math.round(size * 0.34));
  return (
    <span
      className={`ax-medallion ${square ? 'is-square' : ''} ${ultReady ? 'is-ult-ready' : ''}`}
      style={{
        width: size,
        height: size,
        fontSize,
        ['--el-color' as string]: color,
      }}
      title={title ?? name}
    >
      <span className="ax-medallion-bg" />
      <span style={{ position: 'relative', zIndex: 1 }}>{shortMonogram(name)}</span>
      {eidolon !== undefined && eidolon > 0 && <span className="ax-medallion-eidolon">{eidolon}魂</span>}
    </span>
  );
};
