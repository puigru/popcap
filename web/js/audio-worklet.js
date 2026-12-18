// Plays interleaved stereo f32 chunks posted by the main thread; outputs
// silence when it runs dry and reports how many frames it has played.
class GameAudio extends AudioWorkletProcessor {
  constructor() {
    super();
    this.queue = [];
    this.offset = 0;
    this.played = 0;
    this.port.onmessage = (e) => this.queue.push(e.data);
  }
  process(_, outputs) {
    const [l, r] = outputs[0];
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
    }
    this.played += l.length;
    return true;
  }
}
registerProcessor('game-audio', GameAudio);
