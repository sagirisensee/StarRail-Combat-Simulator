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
  upload: '导入战斗日志 · 查看配装',
  timeline: '行动轴排轴工坊',
  battle: '手动战斗排轴',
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
              {backendChecking ? '连接中...' : backendOk ? '引擎已连接' : '离线预览'}
              <SlidersHorizontal size={12} />
            </button>

            {connOpen && (
              <form className="ax-popover-panel" onSubmit={handleSaveBackendUrl}>
                <div style={{ display: 'flex', justifyContent: 'space-between', alignItems: 'center' }}>
                  <strong style={{ fontSize: 13 }}>本地服务连接</strong>
                  <button type="button" className="ax-btn is-ghost is-sm" onClick={() => setConnOpen(false)}>
                    <X size={14} />
                  </button>
                </div>
                <div style={{ fontSize: 12, color: 'var(--ax-ink-muted)' }}>
                  {backendOk
                    ? '已就绪，支持自动搜轴、重新模拟与手动排轴。'
                    : '未连接本地服务，当前仅可离线查看角色面板与行动轴。'}
                </div>
                <label style={{ display: 'grid', gap: 4, fontSize: 12 }}>
                  <span>服务地址（留空使用当前页面地址）</span>
                  <input
                    className="ax-input"
                    value={draftUrl}
                    onChange={(e) => setDraftUrl(e.target.value)}
                    placeholder="http://127.0.0.1:8000"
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
