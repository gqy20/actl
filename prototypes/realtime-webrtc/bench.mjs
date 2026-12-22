import { spawn, execFileSync } from 'node:child_process';
import { once } from 'node:events';
import { existsSync, mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import { createServer } from 'node:http';
import { loadEnvFile } from 'node:process';
import { resolve } from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';

const [mode, audioFile, output] = process.argv.slice(2);
if (!['loopback', 'cloud'].includes(mode) || !audioFile || !output) {
  console.error('Usage: node prototypes/realtime-webrtc/bench.mjs <loopback|cloud> <speech.wav> <report.json>');
  process.exit(2);
}
if (existsSync('.env')) loadEnvFile();
const model = process.env.ACTL_OMNI_REALTIME_MODEL ?? 'qwen3.8-omni-flash-realtime';
const wsUrl = process.env.ACTL_OMNI_REALTIME_WS_URL ??
  `wss://dashscope.aliyuncs.com/api-ws/v1/realtime?model=${encodeURIComponent(model)}`;
const host = process.env.ACTL_OMNI_REALTIME_WEBRTC_HOST;
const wsKey = process.env.ACTL_OMNI_API_KEY;
const rtcKey = process.env.ACTL_OMNI_REALTIME_WEBRTC_API_KEY ?? wsKey;
const workspaceHost = /^[a-z0-9-]+\.(cn-beijing|ap-southeast-1)\.maas\.aliyuncs\.com$/;
if (mode === 'cloud' && (!wsKey || !rtcKey ||
    !workspaceHost.test(host ?? ''))) {
  throw new Error('Cloud mode requires ACTL_OMNI_API_KEY and a regional ACTL_OMNI_REALTIME_WEBRTC_HOST');
}
const wsEndpoint = new URL(wsUrl);
if (mode === 'cloud' && (wsEndpoint.protocol !== 'wss:' ||
    (wsEndpoint.hostname !== 'dashscope.aliyuncs.com' && wsEndpoint.hostname !== 'dashscope-intl.aliyuncs.com' &&
      !workspaceHost.test(wsEndpoint.hostname)) ||
    wsEndpoint.searchParams.get('model') !== model)) {
  throw new Error('WebSocket URL must use the same model and an Aliyun WSS endpoint');
}

// FFmpeg and Chromium need the platform environment only. Keep credentials in this process.
const platformVars = new Set(['systemroot', 'windir', 'temp', 'tmp', 'localappdata', 'userprofile',
  'appdata', 'path', 'programfiles', 'programfiles(x86)', 'programdata', 'comspec', 'public']);
const childEnv = Object.fromEntries(Object.entries(process.env).filter(([key]) => platformVars.has(key.toLowerCase())));
const pcm = execFileSync('ffmpeg', [
  '-v', 'error', '-i', audioFile, '-t', '10', '-ac', '1', '-ar', '16000', '-f', 's16le', 'pipe:1',
], { env: childEnv });
if (pcm.length < 16000 || pcm.length % 2) throw new Error('Supply at least 0.5 s of speech');
const audioChunks = [];
for (let offset = 0; offset < pcm.length; offset += 3200) {
  audioChunks.push(pcm.subarray(offset, offset + 3200));
}
const wavHeader = Buffer.from('524946460000000057415645666d74201000000001000100803e0000007d0000020010006461746100000000', 'hex');
wavHeader.writeUInt32LE(pcm.length + 36, 4);
wavHeader.writeUInt32LE(pcm.length, 40);
const wav = Buffer.concat([wavHeader, pcm]);
const durationMs = pcm.length / 32;
const scenario = process.env.ACTL_BENCH_SCENARIO ?? 'label';
if (!['label', 'scroll-transient'].includes(scenario)) throw new Error('Unknown ACTL_BENCH_SCENARIO');
const instructions = scenario === 'scroll-transient'
  ? 'Read the label that appears in the scrolling view at any point in this turn. If you did not see a label, reply NONE. Respond with the label only, using text.'
  : 'Read the label visible on the screen. Respond with the label only, using text.';
const silenceMs = Number(process.env.ACTL_BENCH_RTC_SILENCE_MS ?? '800');
if (!Number.isInteger(silenceMs) || silenceMs < 200 || silenceMs > 6000) {
  throw new Error('ACTL_BENCH_RTC_SILENCE_MS must be an integer from 200 to 6000');
}

function frameBytes(payload, masked) {
  const bytes = Buffer.byteLength(payload);
  return bytes + 2 + (bytes < 126 ? 0 : bytes < 65536 ? 2 : 8) + (masked ? 4 : 0);
}

async function websocketRun(jpeg) {
  const counts = { audio_bytes: 0, video_bytes: 0, control_bytes: 0, down_bytes: 0 };
  const timeline = {};
  const started = performance.now();
  const mark = (field) => timeline[field] ??= Math.round(performance.now() - started);
  let socket;
  let text = '';
  let signalDone;
  const done = new Promise((resolveDone) => { signalDone = resolveDone; });
  let updated;
  const ready = new Promise((resolveReady) => { updated = resolveReady; });
  const abort = new AbortController();
  const deadline = setTimeout(() => {
    updated(false);
    signalDone({ error: 'WebSocket timeout' });
    abort.abort();
  }, 25_000);
  function send(event, field = 'control_bytes') {
    const payload = JSON.stringify(event);
    counts[field] += frameBytes(payload, true);
    socket?.send(payload);
  }
  try {
    if (mode === 'cloud') {
      socket = new WebSocket(wsUrl, { headers: { Authorization: `Bearer ${wsKey}` } });
      function fail(error) {
        updated(false);
        signalDone({ error });
        abort.abort();
      }
      socket.addEventListener('error', () => fail('WebSocket connection failed'));
      socket.addEventListener('close', () => fail('WebSocket closed before response.done'));
      socket.addEventListener('message', ({ data }) => {
        counts.down_bytes += frameBytes(data, false);
        let event;
        try {
          event = JSON.parse(data);
        } catch {
          return fail('Invalid WebSocket model event');
        }
        if (event.type === 'session.created') {
          send({
            type: 'session.update', session: {
              model, modalities: ['text'], instructions,
              turn_detection: null, audio: { input: { format: { type: 'pcm', sample_rate: 16000 } } },
              video: { input: { representation_compact: 'normal' } },
            },
          });
        }
        if (event.type === 'session.updated') updated(true);
        if (event.type === 'response.created') mark('response_created_ms');
        if (event.type === 'response.text.delta') {
          mark('first_text_ms');
          text += event.delta ?? '';
        }
        if (event.type === 'response.done') {
          mark('response_done_ms');
          const response = event.response;
          signalDone({
            status: response?.status, usage: response?.usage ?? null,
            text: text || response?.output?.flatMap((item) => item.content ?? []).map((part) => part.text ?? '').join(''),
          });
        }
        if (event.type === 'error') fail(`WebSocket model error: ${event.error?.code ?? 'unknown'}`);
      });
    } else {
      updated(true);
    }
    if (await ready) {
      mark('ready_ms');
      mark('media_start_ms');
      const mediaStart = performance.now();
      let sent = 0;
      for (const audio of audioChunks) {
        send({ type: 'input_audio_buffer.append', audio: audio.toString('base64') }, 'audio_bytes');
        sent += audio.length;
        const wait = mediaStart + sent / 32 - performance.now();
        if (socket && wait > 0) await delay(wait, undefined, { signal: abort.signal });
      }
      send({ type: 'input_image_buffer.append', image: jpeg }, 'video_bytes');
      mark('media_end_ms');
      send({ type: 'input_audio_buffer.commit' });
      send({ type: 'response.create' });
      if (!socket) signalDone({ usage: null });
    }
    return { ...await done, timeline, counts, scope: mode === 'loopback' ? 'encoded-client-frames' : 'websocket-text-frames' };
  } catch (error) {
    if (abort.signal.aborted) return { ...await done, timeline, counts };
    throw error;
  } finally {
    clearTimeout(deadline);
    if (socket?.readyState < WebSocket.CLOSING) socket.close();
  }
}

const browserScript = readFileSync(new URL('./peer.mjs', import.meta.url));
const reportPath = resolve(output);
const reportDir = resolve(reportPath, '..');
mkdirSync(reportDir, { recursive: true });
const profile = resolve(reportDir, `rtc-profile-${process.pid}-${Date.now()}`);
const browser = process.env.ACTL_BENCH_CHROMIUM ?? [
  'C:/Program Files/Google/Chrome/Application/chrome.exe',
  'C:/Program Files (x86)/Microsoft/Edge/Application/msedge.exe',
].find(existsSync);
if (!browser) throw new Error('Set ACTL_BENCH_CHROMIUM to Chrome or Edge');
let finish;
let failBrowser;
const result = new Promise((done, fail) => { finish = done; failBrowser = fail; });
const nonce = crypto.randomUUID();
const server = createServer(async (request, response) => {
  const route = request.url;
  try {
    if (request.method === 'GET' && route === `/${nonce}`) {
      response.setHeader('Content-Type', 'text/html; charset=utf-8');
      return response.end('<!doctype html><meta charset="utf-8"><script type="module" src="./peer.mjs"></script>');
    }
    if (request.method === 'GET' && route === '/peer.mjs') {
      response.setHeader('Content-Type', 'text/javascript');
      return response.end(browserScript);
    }
    if (request.method === 'GET' && route === `/${nonce}/wav`) return response.end(wav);
    if (request.method === 'GET' && route === `/${nonce}/config`) {
      return response.end(JSON.stringify({ mode, scenario, durationMs, instructions, silenceMs }));
    }
    if (request.method !== 'POST' || !route.startsWith(`/${nonce}/`)) {
      response.writeHead(404).end();
      return;
    }
    const chunks = [];
    let size = 0;
    for await (const chunk of request) {
      size += chunk.length;
      if (size > 200_000) {
        response.writeHead(413).end();
        return;
      }
      chunks.push(chunk);
    }
    const body = Buffer.concat(chunks).toString();
    if (route.endsWith('/sdp') && mode === 'cloud') {
      const offer = await fetch(`https://${host}/api/v1/webrtc/realtime?model=${encodeURIComponent(model)}`, {
        method: 'POST', headers: { Authorization: `Bearer ${rtcKey}`, 'Content-Type': 'application/sdp' },
        body, redirect: 'error', signal: AbortSignal.timeout(10_000),
      });
      if (!offer.ok) {
        await offer.body?.cancel();
        return response.writeHead(offer.status).end();
      }
      const answer = await offer.text();
      if (answer.length > 200_000) return response.writeHead(502).end();
      response.setHeader('X-SDP-Offer-Bytes', Buffer.byteLength(body));
      response.setHeader('X-SDP-Answer-Bytes', Buffer.byteLength(answer));
      return response.end(answer);
    }
    if (route.endsWith('/ws')) {
      const { jpeg } = JSON.parse(body);
      if (typeof jpeg !== 'string' || !jpeg.startsWith('/9j/')) return response.writeHead(400).end();
      return response.end(JSON.stringify(await websocketRun(jpeg)));
    }
    if (route.endsWith('/result')) {
      const report = JSON.parse(body);
      response.writeHead(204).end();
      finish(report);
      return;
    }
    response.writeHead(404).end();
  } catch {
    response.writeHead(502).end();
  }
});
server.listen(0, '127.0.0.1');
await once(server, 'listening');
const child = spawn(browser, [
  '--headless', '--no-first-run', '--no-default-browser-check', '--mute-audio', '--disable-background-networking',
  '--autoplay-policy=no-user-gesture-required', '--remote-debugging-port=0', `--user-data-dir=${profile}`,
  `http://127.0.0.1:${server.address().port}/${nonce}`,
], { env: childEnv, windowsHide: true, stdio: 'ignore' });
child.once('error', () => failBrowser(new Error('Chromium did not start')));
child.once('exit', (code) => failBrowser(new Error(`Chromium exited before reporting (${code})`)));
const watchdog = setTimeout(() => failBrowser(new Error('Comparison exceeded 75 s')), 75_000);

function cost(usage, region) {
  const audio = usage?.input_tokens_details?.audio_tokens;
  if (![audio, usage?.input_tokens, usage?.output_tokens].every(Number.isFinite) ||
      audio < 0 || usage.input_tokens < audio || usage.output_tokens < 0 ||
      model !== 'qwen3.8-omni-flash-realtime' || !region) return null;
  const [input, audioInput, outputText] = region === 'ap-southeast-1' ? [1.677, 6.781, 5.104] : [1.5, 6, 4.5];
  return ((usage.input_tokens - audio) * input + audio * audioInput + usage.output_tokens * outputText) / 1e6;
}

try {
  const comparison = await result;
  const wsRegion = wsEndpoint.hostname.includes('dashscope-intl') ? 'ap-southeast-1' :
    wsEndpoint.hostname.match(/cn-beijing|ap-southeast-1/)?.[0] ??
    (wsEndpoint.hostname === 'dashscope.aliyuncs.com' ? 'cn-beijing' : null);
  const rtcRegion = host?.match(/cn-beijing|ap-southeast-1/)?.[0] ?? null;
  for (const [lane, region] of [[comparison.websocket, wsRegion], [comparison.webrtc, rtcRegion]]) {
    lane.rmb_estimate = cost(lane.usage, region);
    lane.label_matches = mode === 'cloud' && lane.status === 'completed' ?
      lane.text?.trim().toUpperCase() === 'ACTL BLUE' : null;
    const { media_end_ms: end, first_text_ms: first, response_done_ms: done } = lane.timeline ?? {};
    if (Number.isFinite(end) && Number.isFinite(first)) lane.first_text_after_audio_ms = first - end;
    if (Number.isFinite(end) && Number.isFinite(done)) lane.done_after_audio_ms = done - end;
  }
  const ws = comparison.websocket.counts;
  const rtc = comparison.webrtc.counts;
  const total = (up_bytes, down_bytes) => ({
    up_bytes, down_bytes,
    up_MB_per_audio_min: up_bytes == null ? null : up_bytes * 60000 / durationMs / 1e6,
    down_MB_per_audio_min: down_bytes == null ? null : down_bytes * 60000 / durationMs / 1e6,
  });
  comparison.websocket.traffic = total(ws ? ws.audio_bytes + ws.video_bytes + ws.control_bytes : null,
    mode === 'cloud' ? ws?.down_bytes ?? null : null);
  comparison.webrtc.traffic = total(rtc?.transport_up_bytes ?? null, rtc?.transport_down_bytes ?? null);
  const report = { mode, model, scenario, audio_ms: durationMs, pcm_bytes: pcm.length,
    wsRegion, rtcRegion, rtc_vad_silence_ms: silenceMs, ...comparison };
  writeFileSync(reportPath, JSON.stringify(report, null, 2) + '\n');
  console.log(JSON.stringify(report, null, 2));
  const baselinePass = scenario === 'scroll-transient' ?
    comparison.websocket.text?.trim().toUpperCase() === 'NONE' : comparison.websocket.label_matches;
  if (comparison.websocket.error || comparison.webrtc.error ||
      !(rtc?.video_frames > 0 && rtc.audio_rtp_payload_bytes > 0 && rtc.transport_up_bytes > 0) ||
      (mode === 'cloud' && (!baselinePass || !comparison.webrtc.label_matches))) process.exitCode = 1;
} finally {
  clearTimeout(watchdog);
  server.closeAllConnections();
  server.close();
  const portFile = resolve(profile, 'DevToolsActivePort');
  if (existsSync(portFile)) {
    const [port, path] = readFileSync(portFile, 'utf8').trim().split(/\r?\n/);
    const cdp = new WebSocket(`ws://127.0.0.1:${port}${path}`);
    cdp.addEventListener('open', () => cdp.send('{"id":1,"method":"Browser.close"}'), { once: true });
    await Promise.race([
      new Promise((done) => cdp.addEventListener('close', done, { once: true })),
      delay(3000),
    ]);
    if (cdp.readyState < WebSocket.CLOSING) cdp.close();
  }
  // The profile is kept under target with the evidence. Never close a user's browser.
  child.unref();
}
