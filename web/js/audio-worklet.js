// Plays interleaved stereo f32 chunks posted by the main thread and outputs
// silence when it runs dry. It reports how many queued frames it has played
// (silence excluded) so the main thread can keep a fixed amount queued: a
// count of time alone would let every underrun push later audio back for good.
class GameAudio extends AudioWorkletProcessor {
  constructor(options) {
    super();
    this.queue = [];
    this.offset = 0;
    this.consumed = 0;
    this.blocks = 0;
    const sab = options.processorOptions?.consumed;
    this.shared = sab ? new Int32Array(sab) : null;
    this.port.onmessage = (e) => this.queue.push(e.data);
  }
  process(_, outputs) {
    const [l, r] = outputs[0];
    let used = 0;
    for (let i = 0; i < l.length; i++) {
      while (this.queue.length && this.offset >= this.queue[0].length) {
        this.queue.shift();
        this.offset = 0;
      }
      if (!this.queue.length) {
        l[i] = 0;
        if (r) r[i] = 0;
        continue;
      }
      const c = this.queue[0];
      l[i] = c[this.offset];
      if (r) r[i] = c[this.offset + 1];
      this.offset += 2;
      used++;
    }
    this.consumed += used;
    if (this.shared) Atomics.store(this.shared, 0, this.consumed | 0);
    else if (++this.blocks % 4 === 0 || used < l.length) this.port.postMessage(this.consumed);
    return true;
  }
}
registerProcessor('game-audio', GameAudio);
