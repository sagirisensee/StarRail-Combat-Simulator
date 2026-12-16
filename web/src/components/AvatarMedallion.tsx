import React, { useEffect, useState } from 'react';
import { elementColor } from '../lib/dict';
import { resolveAvatarUrl } from '../lib/assets';

interface AvatarMedallionProps {
  name: string;
  avatarId?: number | string;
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
  avatarId,
  element,
  size = 42,
  eidolon,
  square = false,
  ultReady = false,
  title,
}) => {
  const color = elementColor(element);
  const fontSize = Math.max(11, Math.round(size * 0.34));
  const imgUrl = resolveAvatarUrl(name, avatarId);
  const [imgFailed, setImgFailed] = useState(false);

  useEffect(() => {
    setImgFailed(false);
  }, [imgUrl]);

  const showImg = Boolean(imgUrl && !imgFailed);

  return (
    <span
      className={`ax-medallion ${square ? 'is-square' : ''} ${ultReady ? 'is-ult-ready' : ''} ${showImg ? 'has-img' : ''}`}
      style={{
        width: size,
        height: size,
        fontSize,
        ['--el-color' as string]: color,
      }}
      title={title ?? name}
    >
      <span className="ax-medallion-bg" />
      {showImg ? (
        <img
          className="ax-medallion-img"
          src={imgUrl!}
          alt={name}
          loading="lazy"
          decoding="async"
          onError={() => setImgFailed(true)}
        />
      ) : (
        <span style={{ position: 'relative', zIndex: 1 }}>{shortMonogram(name)}</span>
      )}
      {eidolon !== undefined && eidolon > 0 && <span className="ax-medallion-eidolon">{eidolon}魂</span>}
    </span>
  );
};
