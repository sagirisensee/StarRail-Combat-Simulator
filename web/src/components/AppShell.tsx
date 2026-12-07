import React, { useState } from 'react';
import {
  Activity,
  Cpu,
  Download,
  FileUp,
  Moon,
  RefreshCw,
  SlidersHorizontal,
  Sparkles,
  Sun,
  Swords,
  X,
} from 'lucide-react';
import { useWorkspace } from '../state/workspace';
import type { RoutePage } from '../types';

const NAV_ITEMS: Array<{ id: RoutePage; label: string; icon: React.ReactNode }> = [
  { id: 'upload', label: '日志导入', icon: <FileUp size={18} /> },
  { id: 'timeline', label: '行动轴', icon: <Activity size={18} /> },
  { id: 'battle', label: '手动排轴', icon: <Swords size={18} /> },
];

const ROUTE_TITLES: Record<RoutePage, string> = {
  upload: '实机日志入口 · 配装与对账校验',
  timeline: '行动轴工坊 · 逐动编辑与自动搜轴',
  battle: '手动排轴舞台 · 官方 VM 逐步决策',
};

export const AppShell: React.FC<{ children: React.ReactNode }> = ({ children }) => {
  const {
    route,
    navigate,
    theme,
    toggleTheme,
    backendOk,
    backendChecking,
    apiBaseUrl,
    abilitiesIndexed,
    refreshBackend,
    session,
    activeMeta,
    errorBanner,
    clearError,
    exportTimeline,
  } = useWorkspace();

  const [connOpen, setConnOpen] = useState(false);
  const [draftUrl, setDraftUrl] = useState(apiBaseUrl);
  const [exportMenuOpen, setExportMenuOpen] = useState(false);

  const handleSaveBackendUrl = async (e: React.FormEvent) => {
    e.preventDefault();
    await refreshBackend(draftUrl);
    setConnOpen(false);
  };

  return (
    <div className="ax-shell">
      <aside className="ax-rail" aria-label="主导航">
        <div className="ax-logo" title="星穹排轴工坊 · Astral Axis">
          <Sparkles size={20} />
        </div>
        <nav className="ax-rail-nav">
          {NAV_ITEMS.map((item) => (
            <button
              key={item.id}
              type="button"
              className={`ax-rail-btn ${route === item.id ? 'is-active' : ''}`}
              onClick={() => navigate(item.id)}
            >
              {item.icon}
              <span>{item.label}</span>
            </button>
          ))}
        </nav>
        <div className="ax-rail-footer">
          <button
            type="button"
            className="ax-rail-btn"
            onClick={toggleTheme}
            title={theme === 'light' ? '切换夜览模式' : '切换日间模式'}
          >
            {theme === 'light' ? <Moon size={17} /> : <Sun size={17} />}
            <span>{theme === 'light' ? '夜览' : '日间'}</span>
          </button>
        </div>
      </aside>

      <header className="ax-topbar">
        <div className="ax-breadcrumb">
          <span className="ax-breadcrumb-title">星穹排轴工坊 · {ROUTE_TITLES[route]}</span>
          {activeMeta && (
            <span className="ax-breadcrumb-sub">
              {activeMeta.stage_name} · {activeMeta.final_cycle}T / {activeMeta.final_av.toFixed(1)} AV
            </span>
          )}
        </div>

        <div className="ax-topbar-actions">
          {session && (
            <div className="ax-popover-wrap">
              <button
                type="button"
                className="ax-btn is-sm"
                onClick={() => {
                  setExportMenuOpen((v) => !v);
                  setConnOpen(false);
                }}
              >
                <Download size={14} />
                导出轴文件
              </button>
              {exportMenuOpen && (
                <div className="ax-popover-panel" style={{ width: 220 }}>
                  <strong style={{ fontSize: 13 }}>选择导出格式</strong>
                  <button
                    type="button"
                    className="ax-btn is-sm"
                    onClick={() => {
                      exportTimeline('md');
                      setExportMenuOpen(false);
                    }}
                  >
                    Markdown 战报 (.md)
                  </button>
                  <button
                    type="button"
                    className="ax-btn is-sm"
                    onClick={() => {
                      exportTimeline('json');
                      setExportMenuOpen(false);
                    }}
                  >
                    结构化数据 (.json)
                  </button>
                  <button
                    type="button"
                    className="ax-btn is-sm"
                    onClick={() => {
                      exportTimeline('csv');
                      setExportMenuOpen(false);
                    }}
                  >
                    Excel 表格 (.csv)
                  </button>
                </div>
              )}
            </div>
          )}

          <div className="ax-popover-wrap">
            <button
              type="button"
              className="ax-btn is-sm"
              onClick={() => {
                setDraftUrl(apiBaseUrl);
                setConnOpen((v) => !v);
                setExportMenuOpen(false);
              }}
            >
              <Cpu size={14} />
              <span
                style={{
                  width: 8,
                  height: 8,
                  borderRadius: '50%',
                  background: backendChecking ? 'var(--ax-gold)' : backendOk ? 'var(--ax-teal)' : 'var(--ax-ink-muted)',
                }}
              />
              {backendChecking ? '探测中...' : backendOk ? 'VM 引擎在线' : '离线静态模式'}
              <SlidersHorizontal size={12} />
            </button>

            {connOpen && (
              <form className="ax-popover-panel" onSubmit={handleSaveBackendUrl}>
                <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center' }}>
                  <strong style={{ fontSize: 13 }}>Python VM 引擎连接配置</strong>
                  <button type="button" className="ax-btn is-ghost is-sm" onClick={() => setConnOpen(false)}>
                    <X size={14} />
                  </button>
                </div>
                <div style={{ fontSize: 12, color: 'var(--ax-ink-muted)' }}>
                  {backendOk
                    ? `已就绪（索引能力数: ${abilitiesIndexed}）。支持官方 <0.0001% 对账、自动搜轴与逐动手动排轴。`
                    : '未检测到运行中的后端。纯静态页面仍可离线解析 V2 日志、展示角色卡与导出轴文件。'}
                </div>
                <label style={{ display: 'grid', gap: 4, fontSize: 12 }}>
                  <span>引擎地址（留空使用同源 ./api，本地默认 http://127.0.0.1:8765）</span>
                  <input
                    className="ax-input"
                    value={draftUrl}
                    onChange={(e) => setDraftUrl(e.target.value)}
                    placeholder="http://127.0.0.1:8765"
                  />
                </label>
                <div style={{ display: 'flex', gap: 8, justifyContent: 'flex-end' }}>
                  <button
                    type="button"
                    className="ax-btn is-sm"
                    onClick={() => {
                      setDraftUrl('http://127.0.0.1:8765');
                    }}
                  >
                    本地默认
                  </button>
                  <button type="submit" className="ax-btn is-sm is-brand">
                    <RefreshCw size={13} />
                    保存并重连
                  </button>
                </div>
              </form>
            )}
          </div>
        </div>
      </header>

      <main className="ax-main">
        <div className="ax-container">
          {errorBanner && (
            <div
              className="ax-card"
              style={{
                padding: '10px 14px',
                borderColor: 'var(--ax-danger)',
                background: 'var(--ax-danger-soft)',
                display: 'flex',
                alignItems: 'center',
                justifyContent: 'space-between',
                gap: 12,
              }}
            >
              <span style={{ color: 'var(--ax-danger)', fontWeight: 600, fontSize: 13 }}>{errorBanner}</span>
              <button type="button" className="ax-btn is-ghost is-sm" onClick={clearError}>
                <X size={14} />
              </button>
            </div>
          )}
          {children}
        </div>
      </main>
    </div>
  );
};
