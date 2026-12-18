// WebAudio output for the emulated DirectSound mixer.  The runtime mixes on
// demand (rt_audio_render), and its sound-buffer play cursors advance only by
// what was rendered, so the game's streaming code runs on the real audio
// clock.  A timer keeps about LEAD seconds of audio queued in the worklet.
const LEAD = 0.08;

export async function createAudio(render) {
  const ctx = new AudioContext({ latencyHint: 'interactive' });
  await ctx.audioWorklet.addModule(new URL('./audio-worklet.js', import.meta.url));
  const node = new AudioWorkletNode(ctx, 'game-audio', { outputChannelCount: [2] });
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
  let started = null;
  let wall = performance.now();
  const pump = () => {
    const now = performance.now();
    if (ctx.state !== 'running') {
      // no audible output yet (browsers wait for a user gesture): keep the
      // game's audio clock moving in real time and drop the samples, or
      // streaming code waiting for its play cursor would stall the game
      const frames = Math.min(Math.floor(((now - wall) / 1000) * rate), rate / 4);
      if (frames >= 128) { render(frames); wall = now; }
      started = null;
      return;
    }
    wall = now;
    if (started === null) { started = ctx.currentTime; sent = 0; }
    const consumed = (ctx.currentTime - started) * rate;
    let need = Math.floor(consumed + LEAD * rate - sent);
    // after a stall (background tab) do not try to catch up on lost time
    if (need > rate) { sent = Math.floor(consumed); need = Math.floor(LEAD * rate); }
    if (need >= 128) {
      const pcm = render(need);
      node.port.postMessage(pcm, [pcm.buffer]);
      sent += need;
    }
  };
  const timer = setInterval(pump, 10);
  return {
    rate,
    get state() { return ctx.state; },
    get tap() { return tap && { ...tap, rms: Math.sqrt(tap.sumSq / Math.max(1, tap.n)) }; },
    resume: () => ctx.resume(),
    set muted(m) { gain.gain.value = m ? 0 : 1; },
    close() { clearInterval(timer); ctx.close(); },
  };
}
