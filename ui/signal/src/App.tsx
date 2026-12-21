import { useEffect, useState } from 'react';
import type { Snapshot } from './model.ts';
import { bridge, parseSnapshot, sendCommand, sendHeight, sendReady } from './bridge.ts';
import { summaryLines } from './model.ts';

type Tab = 'records' | 'diagnostics';
type Pending = 'start' | 'pause' | 'continue' | 'stop';
const pendingLabels: Record<Pending, string> = { start: '正在连接', pause: '正在暂停', continue: '正在继续', stop: '正在停止' };

const fallback: Snapshot = {
  version: 1,
  title: 'ACTL',
  status: '',
  tone: 'neutral',
  body: '',
  records: '步骤记录暂不可读。',
  diagnostics: '诊断信息暂不可读。',
  feedback: '',
  primary: '开始会话',
  primaryEnabled: false,
  stop: '',
  shortcut: '',
  view: 'idle',
};

function Summary({ body }: { body: string }) {
  const lines = summaryLines(body);
  const hasProgress = /\d+\s*\/\s*\d+/.test(lines[0] ?? '');
  return <div className="summary">{lines.map((line, index) => <p key={`${index}-${line}`} className={hasProgress && index === 0 ? 'metrics' : hasProgress && index === 1 ? 'current-step' : 'reason'}>{line}</p>)}</div>;
}

export function App() {
  const [snapshot, setSnapshot] = useState<Snapshot>(fallback);
  const [tab, setTab] = useState<Tab>('records');
  const [pending, setPending] = useState<Pending | null>(null);

  useEffect(() => {
    if (!bridge) return;
    const listener = (event: { data: unknown }) => {
      const next = parseSnapshot(event.data);
      if (next) setSnapshot(next);
    };
    bridge.addEventListener('message', listener);
    sendReady();
    return () => undefined;
  }, []);

  useEffect(() => {
    const node = document.getElementById('content');
    if (!node || !bridge) return;
    const report = () => sendHeight(Math.ceil(node.getBoundingClientRect().height));
    const observer = new ResizeObserver(report);
    observer.observe(node);
    report();
    return () => observer.disconnect();
  }, []);

  const idle = snapshot.view === 'idle';
  const realtime = snapshot.view === 'realtime';
  const session = idle || realtime;
  useEffect(() => {
    if (!pending) return;
    if ((pending === 'start' && (!idle || snapshot.feedback)) ||
        (pending === 'pause' && (!realtime || snapshot.phase === 'paused')) ||
        (pending === 'continue' && (!realtime || snapshot.phase !== 'paused')) ||
        (pending === 'stop' && !realtime)) {
      setPending(null);
      return;
    }
    const timer = setTimeout(() => setPending(null), pending === 'start' ? 8000 : 3500);
    return () => clearTimeout(timer);
  }, [idle, realtime, snapshot.phase, snapshot.feedback, pending]);
  useEffect(() => {
    document.body.dataset.tone = snapshot.tone;
  }, [snapshot.tone]);

  const actions = (snapshot.primary || snapshot.stop || snapshot.shortcut) && <footer id="preview-footer">
    {snapshot.primary && <button className="primary" disabled={!snapshot.primaryEnabled || pending !== null} aria-busy={pending === 'start'} onClick={() => {
      if (idle) setPending('start');
      else if (realtime) setPending(snapshot.phase === 'paused' ? 'continue' : 'pause');
      sendCommand('primary');
    }}>
      {pending === 'start' && <span className="session-spinner" aria-hidden="true" />}
      {idle && pending !== 'start' && <svg aria-hidden="true" viewBox="0 0 24 24" width="18" height="18" fill="none" stroke="currentColor" strokeWidth="1.75" strokeLinecap="round">
        <rect x="9" y="3" width="6" height="12" rx="3" />
        <path d="M5 11v1a7 7 0 0 0 14 0v-1M12 19v3m-3 0h6" />
      </svg>}
      {pending === 'start' ? pendingLabels.start : snapshot.primary}
    </button>}
    {snapshot.stop && <button className="danger" disabled={snapshot.phase === 'stopping' || pending === 'stop'} onClick={() => { if (realtime) setPending('stop'); sendCommand('stop'); }}>{snapshot.stop}</button>}
    {!session && snapshot.shortcut && <span id="preview-shortcut">{snapshot.shortcut}</span>}
  </footer>;
  const showDetails = !idle && (!realtime || snapshot.records || snapshot.diagnostics);
  const selectedTab = realtime && !snapshot.records ? 'diagnostics' : tab;

  return <>
    <main id="content">
      <header className="session-header">
        <span className="session-mark" aria-hidden="true">●</span>
        <span className="session-name">ACTL</span>
      </header>
      {session && <div className="session-actions">{actions}
        {realtime && <span id="status" data-phase={pending ? 'pending' : snapshot.phase} role="status">
          {!pending && (snapshot.phase === 'hearing' || snapshot.phase === 'answering') && <span className="session-wave" aria-hidden="true"><i /><i /><i /></span>}
          {pending ? pendingLabels[pending] : snapshot.status}
        </span>}
      </div>}
      {realtime && typeof snapshot.micEnabled === 'boolean' && <button className="screen-toggle" aria-pressed={!snapshot.micEnabled} disabled={snapshot.phase === 'stopping'} onClick={() => sendCommand('mic')}>
        {snapshot.micEnabled ? '静音麦克风' : '打开麦克风'}
      </button>}
      {realtime && typeof snapshot.screenEnabled === 'boolean' && <button className="screen-toggle" aria-pressed={snapshot.screenEnabled} disabled={snapshot.phase === 'stopping'} onClick={() => sendCommand('screen')}>
        {snapshot.screenEnabled ? '停止共享屏幕' : '共享屏幕'}
      </button>}
      {realtime && snapshot.caption && <p className="caption" aria-label="回答字幕">{snapshot.caption}</p>}
      {!session && <section aria-labelledby="status">
        <h1 id="status" data-tone={snapshot.tone}>{snapshot.status}</h1>
        <Summary body={snapshot.body} />
        {snapshot.feedback && <p id="feedback" role="status">{snapshot.feedback}</p>}
      </section>}
      {session && snapshot.feedback && <p id="feedback" role="status">{snapshot.feedback}</p>}
      {showDetails && <>
        <nav id="detail-tabs" aria-label="会话视图">
          {(['records', 'diagnostics'] as const).filter(name => !realtime || snapshot[name]).map(name => <button key={name} aria-selected={selectedTab === name} onClick={() => { setTab(name); sendCommand('tab', { tab: name }); }}>{name === 'records' ? '记录' : '诊断'}</button>)}
        </nav>
        <section className="detail-panel"><pre>{snapshot[selectedTab]}</pre></section>
      </>}
      {!session && actions}
    </main>
  </>;
}
