import { $, clock, perFrame } from '/util.js';
import { t } from '/lang.js';

const RATE = 16000;
/** No more than this many pieces of 0.1 s in one request. */
const BATCH = 600;
const canvas = $('recWave');
const pen = canvas.getContext('2d');
const sleep = (ms) => new Promise((done) => setTimeout(done, ms));

function trouble(e) {
  if (e.name === 'NotFoundError') return t('No microphone found. Connect it and try again');
  if (e.name === 'NotAllowedError') return t('No access to the microphone. Allow it in Windows: Settings, Privacy & security, Microphone');
  if (e.name === 'NotReadableError') return t('The microphone is busy with another program');
  return t('Could not turn the microphone on: {0}', e.message);
}

/** The microphone: takes the sound, sends it to the program and draws the level. */
export class Mic {
  /** `onLost(error)`: the recording has broken off by itself. */
  constructor({ onLost }) {
    this.onLost = onLost;
    this.reset();
    new ResizeObserver(() => this.draw()).observe(canvas);
    new MutationObserver(() => this.draw()).observe(document.documentElement, { attributeFilter: ['data-theme'] });
  }

  reset() {
    /** The recording the sound goes to; null when the microphone is off. */
    this.id = null;
    this.queue = [];
    this.sent = 0;
    this.pieces = 0;
    this.levels = [];
    this.sending = null;
  }

  /** Turns the microphone on. What is said before `begin` is not lost. */
  async open() {
    this.reset();
    try {
      this.stream = await navigator.mediaDevices.getUserMedia({
        // Noise suppression is made for the human ear, it takes sounds away from the model.
        audio: { channelCount: 1, echoCancellation: false, noiseSuppression: false, autoGainControl: true },
      });
      this.context = new AudioContext({ sampleRate: RATE });
      await this.context.audioWorklet.addModule('/mic-worklet.js');
      const node = new AudioWorkletNode(this.context, 'tool-mic', { numberOfOutputs: 0, channelCount: 1, channelCountMode: 'explicit' });
      node.port.onmessage = ({ data }) => this.hear(data);
      this.context.createMediaStreamSource(this.stream).connect(node);
      this.stream.getAudioTracks()[0].onended = () => this.id && this.onLost(new Error(t('The microphone was disconnected')));
      await this.context.resume();
    } catch (e) {
      this.close();
      throw new Error(trouble(e));
    }
  }

  /** Sends the sound to recording `id`; `offset` is how long it already is, s. */
  begin(id, offset) {
    this.id = id;
    this.offset = offset;
    this.pump();
  }

  hear({ pcm, peak }) {
    this.queue.push(pcm);
    this.levels.push(peak);
    if (this.levels.length > 2000) this.levels.splice(0, 1000);
    this.pieces++;
    this.draw();
    this.pump();
  }

  pump() {
    if (!this.id || this.sending) return this.sending;
    this.sending = this.sendAll().catch((e) => this.id && this.onLost(e)).finally(() => (this.sending = null));
    return this.sending;
  }

  async sendAll() {
    while (this.queue.length) {
      const pieces = this.queue.slice(0, BATCH);
      const body = new Blob(pieces);
      for (let tries = 1; ; tries++) {
        const resp = await fetch(`/api/mic/${this.id}/sound?at=${this.sent}`, { method: 'POST', body }).catch(() => null);
        if (resp?.ok) break;
        if (resp || tries > 5) throw new Error(t('The recording has stopped'));
        await sleep(200 * tries);
      }
      this.queue.splice(0, pieces.length);
      this.sent += body.size / 2;
    }
  }

  /** Sends the rest and turns the microphone off. */
  async stop() {
    const id = this.id;
    this.close();
    await this.pump();
    this.id = null;
    return id;
  }

  close() {
    this.stream?.getTracks().forEach((track) => {
      track.onended = null;
      track.stop();
    });
    this.context?.close();
    this.stream = this.context = null;
  }

  // --- Level ---

  draw = perFrame(() => {
    if (!this.id) return;
    $('recTime').textContent = clock(this.offset + this.pieces / 10);
    const w = canvas.clientWidth;
    const h = canvas.clientHeight;
    if (!w) return;
    const scale = devicePixelRatio;
    canvas.width = Math.round(w * scale);
    canvas.height = Math.round(h * scale);
    pen.scale(scale, scale);
    pen.fillStyle = getComputedStyle(document.documentElement).getPropertyValue('--ink');
    const bars = new Path2D();
    for (let i = 0; i < Math.ceil(w / 5); i++) {
      // The square root lifts quiet speech, as in the waveform of a finished recording.
      const bar = 3 + Math.sqrt(this.levels.at(-1 - i) ?? 0) * (h - 9);
      bars.roundRect(w - 4 - i * 5, (h - bar) / 2, 3, bar, 1.5);
    }
    pen.fill(bars);
  });
}
