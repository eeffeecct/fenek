// Runs in the audio thread: collects the sound of the microphone into pieces of 0.1 s.
const PIECE = 1600;

registerProcessor('tool-mic', class extends AudioWorkletProcessor {
  pcm = new Int16Array(PIECE);
  size = 0;
  peak = 0;

  process([input]) {
    for (const v of input[0] ?? []) {
      this.pcm[this.size++] = Math.max(-1, Math.min(1, v)) * 32767;
      this.peak = Math.max(this.peak, Math.abs(v));
      if (this.size === PIECE) {
        this.port.postMessage({ pcm: this.pcm, peak: this.peak }, [this.pcm.buffer]);
        this.pcm = new Int16Array(PIECE);
        this.size = 0;
        this.peak = 0;
      }
    }
    return true;
  }
});
