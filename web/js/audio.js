// WebAudio output for the emulated DirectSound mixer.  The runtime mixes on
// demand (rt_audio_render), and its sound-buffer play cursors advance only by
// what was rendered, so the game's streaming code runs on the real audio
// clock.  A timer keeps LEAD seconds of audio queued in the worklet, measured
// by what the worklet has really played: a sound the game starts is heard
// LEAD seconds later at most, however often the timer ran late.
const LEAD = 0.06;

export async function createAudio(render) {
  const ctx = new AudioContext({ latencyHint: 'interactive' });
  await ctx.audioWorklet.addModule(new URL('./audio-worklet.js', import.meta.url));
  // frames the worklet has played from the queue: shared memory when the page
  // is cross-origin isolated, else messages
  const sab = typeof SharedArrayBuffer === 'function' && self.crossOriginIsolated ? new SharedArrayBuffer(4) : null;
  const shared = sab ? new Int32Array(sab) : null;
  let reported = 0;
  const node = new AudioWorkletNode(ctx, 'game-audio', { outputChannelCount: [2], processorOptions: { consumed: sab } });
  if (!sab) node.port.onmessage = (e) => (reported = e.data);
  const played = () => (shared ? Atomics.load(shared, 0) : reported);
  const gain = ctx.createGain();
  node.connect(gain).connect(ctx.destination);
  // test hook: ?audiotap=1 measures what the worklet actually outputs
  let tap = null;
  if (new URLSearchParams(location.search).has('audiotap')) {
    const an = ctx.createAnalyser();
    an.fftSize = 2048;
    node.connect(an);
    tap = { peak: 0, sumSq: 0, n: 0, nonSilentBlocks: 0, blocks: 0 };
    const buf = new Float32Array(an.fftSize);
    setInterval(() => {
      an.getFloatTimeDomainData(buf);
      let p = 0, s = 0;
      for (const v of buf) { p = Math.max(p, Math.abs(v)); s += v * v; }
      tap.peak = Math.max(tap.peak, p); tap.sumSq += s; tap.n += buf.length; tap.blocks++;
      if (p > 0.01) tap.nonSilentBlocks++;
    }, 46);
  }
  const rate = ctx.sampleRate;
  let sent = 0;
  let wall = performance.now();
  const stats = { underruns: 0, maxQueued: 0 };
  const pump = () => {
    const now = performance.now();
    if (ctx.state !== 'running') {
      // no audible output yet (browsers wait for a user gesture): keep the
      // game's audio clock moving in real time and drop the samples, or
      // streaming code waiting for its play cursor would stall the game
      const frames = Math.min(Math.floor(((now - wall) / 1000) * rate), rate / 4);
      if (frames >= 128) { render(frames); wall = now; }
      return;
    }
    // after a stall (background tab) the game's clock skips ahead with the
    // samples dropped, as while suspended
    const gap = now - wall;
    wall = now;
    if (gap > 500) render(Math.min(Math.floor((gap / 1000) * rate), rate));
    const queued = (sent - played()) | 0;
    if (queued <= 0) stats.underruns++;
    stats.maxQueued = Math.max(stats.maxQueued, queued);
    const need = Math.floor(LEAD * rate) - Math.max(0, queued);
    if (need >= 128) {
      const pcm = render(need);
      node.port.postMessage(pcm, [pcm.buffer]);
      sent = (sent + need) | 0;
    }
  };
  const timer = setInterval(pump, 10);
  return {
    rate,
    stats,
    /// audio queued in the worklet right now, in milliseconds
    get queuedMs() { return (((sent - played()) | 0) / rate) * 1000; },
    get state() { return ctx.state; },
    get tap() { return tap && { ...tap, rms: Math.sqrt(tap.sumSq / Math.max(1, tap.n)) }; },
    resume: () => ctx.resume(),
    set muted(m) { gain.gain.value = m ? 0 : 1; },
    close() { clearInterval(timer); ctx.close(); },
  };
}
