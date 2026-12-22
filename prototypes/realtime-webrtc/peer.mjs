const base = location.pathname;
const config = await fetch(`${base}/config`).then((response) => response.json());
const delay = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

const canvas = document.createElement('canvas');
canvas.width = 640;
canvas.height = 480;
document.body.append(canvas);
const context = canvas.getContext('2d');
function draw(ms) {
  context.fillStyle = '#f6f5f1';
  context.fillRect(0, 0, 640, 480);
  context.fillStyle = '#273047';
  context.fillRect(0, 0, 640, 55);
  context.fillStyle = '#fff';
  for (const x of [24, 42, 60]) {
    context.beginPath();
    context.arc(x, 27, 4, 0, 2 * Math.PI);
    context.fill();
  }
  context.fillStyle = '#1459a1';
  context.font = 'bold 70px sans-serif';
  if (config.scenario === 'scroll-transient') {
    context.save();
    context.beginPath();
    context.rect(0, 66, 640, 330);
    context.clip();
    const y = 365 - ms * (450 / config.durationMs);
    for (const offset of [-100, 0, 100, 200, 300, 400]) {
      context.fillStyle = '#dce3eb';
      context.fillRect(42, y + offset, 556, 69);
    }
    context.fillStyle = '#1459a1';
    context.fillText('ACTL BLUE', 105, y + 58);
    context.restore();
  } else {
    context.fillText('ACTL BLUE', 105, 245);
  }
  context.fillRect(30 + Math.floor(ms / 500) * 23, 305, 80, 12);
}

function waitFor(target, event, check, label) {
  return new Promise((resolve, reject) => {
    const timer = setTimeout(() => finish(new Error(`${label} timed out`)), 10_000);
    function finish(error) {
      clearTimeout(timer);
      target.removeEventListener(event, changed);
      error ? reject(error) : resolve();
    }
    function changed() {
      if (check()) finish();
    }
    target.addEventListener(event, changed);
    changed();
  });
}

async function runRtc() {
  const pc = new RTCPeerConnection({ iceServers: [] });
  const loopback = config.mode === 'loopback' ? new RTCPeerConnection({ iceServers: [] }) : null;
  const audio = new AudioContext({ sampleRate: 48000 });
  const audioTrack = audio.createMediaStreamDestination();
  const videoTrack = canvas.captureStream(0).getVideoTracks()[0];
  const timeline = {};
  const started = performance.now();
  const mark = (field) => timeline[field] ??= Math.round(performance.now() - started);
  const sdp = {};
  let interval;
  let failure;
  let channel;
  let updated = false;
  let finalResponse;
  let text = '';
  let firstText;
  let created;
  const responses = [];
  const [audioSender, videoSender] = ['audio', 'video'].map(
    (kind) => pc.addTransceiver(kind, { direction: 'sendonly' }).sender,
  );
  const counts = { data_up_bytes: 0, data_down_bytes: 0 };
  function bind(data) {
    data.onmessage = ({ data: payload }) => {
      counts.data_down_bytes += new TextEncoder().encode(payload).length;
      const event = JSON.parse(payload);
      switch (event.type) {
        case 'session.created':
          if (channel) break;
          channel = data;
          const update = JSON.stringify({
            type: 'session.update', session: {
              modalities: ['text'], instructions: config.instructions,
              turn_detection: { type: 'server_vad', silence_duration_ms: config.silenceMs },
              video: { input: { representation_compact: 'normal' } },
            },
          });
          data.send(update);
          counts.data_up_bytes += new TextEncoder().encode(update).length;
          break;
        case 'session.updated':
          updated = true;
          break;
        case 'input_audio_buffer.speech_started':
          mark('speech_started_ms');
          break;
        case 'input_audio_buffer.speech_stopped':
          mark('speech_stopped_ms');
          break;
        case 'response.created':
          created = Math.round(performance.now() - started);
          text = '';
          firstText = undefined;
          break;
        case 'response.text.delta':
          firstText ??= Math.round(performance.now() - started);
          text += event.delta ?? '';
          break;
        case 'response.done':
          responses.push({ status: event.response?.status, usage: event.response?.usage ?? null,
            created_ms: created, first_text_ms: firstText, done_ms: Math.round(performance.now() - started) });
          if (event.response?.status === 'completed') {
            finalResponse = event.response;
            timeline.response_created_ms = created;
            timeline.first_text_ms = firstText;
            timeline.response_done_ms = responses.at(-1).done_ms;
          }
          break;
        case 'error':
          failure = `WebRTC model error: ${event.error?.code ?? 'unknown'}`;
          break;
      }
    };
  }
  pc.ondatachannel = ({ channel: remote }) => bind(remote);
  bind(pc.createDataChannel('oai-events'));
  const waitIce = (peer) => waitFor(peer, 'icegatheringstatechange', () => peer.iceGatheringState === 'complete', 'ICE');
  try {
    const sample = await fetch(`${base}/wav`).then((response) => response.arrayBuffer());
    const speech = await audio.decodeAudioData(sample);
    if (loopback) {
      loopback.ondatachannel = ({ channel: remote }) => {
        remote.onopen = () => remote.send(JSON.stringify({ type: 'session.created' }));
        remote.onmessage = ({ data }) => {
          if (JSON.parse(data).type === 'session.update') remote.send(JSON.stringify({ type: 'session.updated' }));
        };
      };
    }
    await pc.setLocalDescription(await pc.createOffer());
    await waitIce(pc);
    const offer = pc.localDescription.sdp;
    if (loopback) {
      await loopback.setRemoteDescription({ type: 'offer', sdp: offer });
      await loopback.setLocalDescription(await loopback.createAnswer());
      await waitIce(loopback);
      await pc.setRemoteDescription(loopback.localDescription);
    } else {
      const response = await fetch(`${base}/sdp`, { method: 'POST', body: offer, signal: AbortSignal.timeout(12_000) });
      if (!response.ok) throw new Error(`WebRTC SDP HTTP ${response.status}`);
      sdp.offer_bytes = Number(response.headers.get('X-SDP-Offer-Bytes'));
      sdp.answer_bytes = Number(response.headers.get('X-SDP-Answer-Bytes'));
      const answer = (await response.text()).trim().replace(/\r?\n/g, '\r\n') + '\r\n';
      await pc.setRemoteDescription({ type: 'answer', sdp: answer });
    }
    mark('sdp_ms');
    const readyAt = performance.now() + 10_000;
    while (!updated && !failure && pc.connectionState !== 'failed' && performance.now() < readyAt) await delay(40);
    if (!updated) throw new Error(failure ?? `WebRTC model setup timed out (${pc.connectionState})`);
    mark('ready_ms');

    await audioSender.replaceTrack(audioTrack.stream.getAudioTracks()[0]);
    await videoSender.replaceTrack(videoTrack);
    await audio.resume();
    const source = audio.createBufferSource();
    source.buffer = speech;
    source.connect(audioTrack);
    const mediaStarted = performance.now();
    function frame() {
      draw(performance.now() - mediaStarted);
      videoTrack.requestFrame();
    }
    frame();
    interval = setInterval(frame, 500);
    mark('media_start_ms');
    await new Promise((done) => {
      source.onended = done;
      source.start();
    });
    mark('media_end_ms');
    // Keep sending silence so server VAD can close its turn. Stop the video once the speech ends.
    clearInterval(interval);
    await videoSender.replaceTrack(null);
    if (loopback) {
      await delay(300);
    } else {
      const replyAt = performance.now() + 16_000;
      while (!finalResponse && !failure && pc.connectionState !== 'failed' && performance.now() < replyAt) await delay(40);
      if (!finalResponse) throw new Error(failure ?? 'WebRTC response.done timed out');
    }
  } catch (error) {
    failure = error.message;
  } finally {
    clearInterval(interval);
    try {
      const stats = await pc.getStats();
      for (const record of stats.values()) {
        if (record.type === 'outbound-rtp') {
          counts[`${record.kind}_rtp_payload_bytes`] = record.bytesSent;
          counts[`${record.kind}_rtp_header_bytes`] = record.headerBytesSent;
          if (record.kind === 'video') counts.video_frames = record.framesEncoded;
        }
        if (record.type === 'transport' && record.selectedCandidatePairId) {
          counts.transport_up_bytes = record.bytesSent;
          counts.transport_down_bytes = record.bytesReceived;
          counts.candidate_protocol = stats.get(stats.get(record.selectedCandidatePairId)?.localCandidateId)?.protocol;
        }
      }
    } finally {
      pc.close();
      loopback?.close();
      videoTrack.stop();
      for (const track of audioTrack.stream.getTracks()) track.stop();
      await audio.close();
    }
  }
  text ||= finalResponse?.output?.flatMap((item) => item.content ?? []).map((part) => part.text ?? '').join('') ?? '';
  return { ...(failure && { error: failure }), status: finalResponse?.status, responses, timeline, sdp, counts,
    text, usage: finalResponse?.usage ?? null, scope: 'chromium-webrtc-stats' };
}

// shortcut: one latest JPEG per turn mirrors the default ACTL rolling screen context for this one-turn fixture.
draw(config.durationMs);
const jpeg = canvas.toDataURL('image/jpeg', 0.75).split(',')[1];
async function runWs() {
  const response = await fetch(`${base}/ws`, {
    method: 'POST', body: JSON.stringify({ jpeg }), signal: AbortSignal.timeout(30_000),
  });
  if (!response.ok) throw new Error(`WebSocket runner HTTP ${response.status}`);
  return response.json();
}
async function reportLane(run) {
  try {
    return await run();
  } catch (error) {
    return { error: error.message, usage: null };
  }
}
const websocket = await reportLane(runWs);
const webrtc = await reportLane(runRtc);
await fetch(`${base}/result`, {
  method: 'POST', body: JSON.stringify({ websocket, webrtc, fixture: { width: 640, height: 480, rtc_fps: 2,
    ws_jpeg_bytes: Math.floor(jpeg.replace(/=+$/, '').length * 3 / 4) } }),
});
