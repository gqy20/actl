import { useEffect, useMemo, useState } from 'react';
import type { Snapshot } from './model.ts';
import { bridge, parseSnapshot, sendCommand, sendHeight, sendReady } from './bridge.ts';
import { summaryLines } from './model.ts';

type Tab = 'records' | 'diagnostics';

const fallback: Snapshot = {
  version: 1,
  title: 'ACTL',
  status: '准备开始',
  tone: 'neutral',
  body: '点击麦克风开始实时会话。',
  records: '步骤记录暂不可读。',
  diagnostics: '诊断信息暂不可读。',
  feedback: '',
  primary: '🎙 开始',
  primaryEnabled: true,
  stop: '',
  shortcut: '',
};

function Summary({ body }: { body: string }) {
  const lines = summaryLines(body);
  const hasProgress = /\d+\s*\/\s*\d+/.test(lines[0] ?? '');
  return <div className="summary">{lines.map((line, index) => <p key={`${index}-${line}`} className={hasProgress && index === 0 ? 'metrics' : hasProgress && index === 1 ? 'current-step' : 'reason'}>{line}</p>)}</div>;
}

export function App() {
  const [snapshot, setSnapshot] = useState<Snapshot>(fallback);
  const [tab, setTab] = useState<Tab>('records');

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

  const lines = useMemo(() => summaryLines(snapshot.body), [snapshot.body]);
  const idle = snapshot.status === '准备开始';
  useEffect(() => {
    document.body.dataset.tone = snapshot.tone;
    void lines;
  }, [snapshot.tone, lines]);

  return <>
    <main id="content">
      <header className="session-header">
        <span className="session-mark" aria-hidden="true">●</span>
        <span className="session-name">ACTL</span>
      </header>
      <section aria-labelledby="status">
        <h1 id="status" data-tone={snapshot.tone}>{snapshot.status}</h1>
        <Summary body={snapshot.body} />
        {snapshot.feedback && <p id="feedback" role="status">{snapshot.feedback}</p>}
      </section>
      {!idle && <>
        <nav id="detail-tabs" aria-label="会话视图">
          {(['records', 'diagnostics'] as const).map(name => <button key={name} aria-selected={tab === name} onClick={() => { setTab(name); sendCommand('tab', { tab: name }); }}>{name === 'records' ? '记录' : '诊断'}</button>)}
        </nav>
        <section className="detail-panel"><pre>{tab === 'records' ? snapshot.records : snapshot.diagnostics}</pre></section>
      </>}
      {(snapshot.primary || snapshot.stop || snapshot.shortcut) && <footer id="preview-footer">
        {snapshot.primary && <button className="primary" disabled={!snapshot.primaryEnabled} onClick={() => sendCommand('primary')}>{snapshot.primary}</button>}
        {snapshot.stop && <button className="danger" onClick={() => sendCommand('stop')}>{snapshot.stop}</button>}
        {snapshot.shortcut && <span id="preview-shortcut">{snapshot.shortcut}</span>}
      </footer>}
    </main>
  </>;
}
