import { $, clamp, clock, drag, icon, perFrame, setIcon, store, svg } from '/util.js';
import { menu, toast } from '/ui.js';
import { lang, t } from '/lang.js';

const RATES = [0.75, 1, 1.25, 1.5, 1.75, 2, 2.5];
const media = $('media');
const canvas = $('waveCanvas');
const pen = canvas.getContext('2d');

/** The player at the bottom: waveform, seeking, speed, floating video. */
export class Player {
  constructor({ onTime, onState }) {
    this.onTime = onTime;
    this.onState = onState;
    this.rec = null;
    this.peaks = [];
    this.rate = store.get('rate', 1);
    this.places = store.get('places', {});
    this.volume(store.get('volume', 1));
    this.setRate(this.rate);

    $('playBtn').onclick = () => this.toggle();
    $('backward').onclick = () => this.skip(-10);
    $('forward').onclick = () => this.skip(10);
    media.onclick = () => this.toggle();
    media.ondblclick = () => this.fullscreen();
    $('rateBtn').onclick = (e) => menu(e.currentTarget, RATES.map((r) => ({
      text: r === 1 ? t('Normal') : `${r.toLocaleString(lang)}×`,
      icon: r === this.rate ? 'check' : 'none',
      run: () => this.setRate(r),
    })));
    $('volBtn').onclick = (e) => this.volumeMenu(e.currentTarget);
    $('videoBtn').onclick = () => this.showScreen($('screen').hidden);
    $('screenX').onclick = () => this.showScreen(false);
    $('screenBig').onclick = () => this.fullscreen();
    document.addEventListener('fullscreenchange', () => {
      const on = !!document.fullscreenElement;
      media.controls = on;
      window.ipc?.postMessage(JSON.stringify({ type: 'fullscreen', on }));
    });
    drag($('screenGrip'), (e) => {
      const width = $('screen').offsetWidth;
      const set = (w) => this.screenWidth(clamp(w, 200, 900));
      return {
        move: (m) => set(width + e.clientX - m.clientX),
        end: () => store.set('screen', $('screen').offsetWidth),
      };
    });
    this.screenWidth(store.get('screen', 300));

    media.onplay = () => this.playing(true);
    media.onpause = () => this.playing(false);
    media.onended = () => this.savePlace(0);
    media.onseeked = () => this.tick(true);
    media.onwaiting = () => this.waiting(!media.paused);
    media.onplaying = () => this.waiting(false);
    media.onloadedmetadata = () => this.ready();
    media.onerror = () => this.broken();

    const wave = $('wave');
    const timeAt = (e) => {
      const r = wave.getBoundingClientRect();
      return clamp((e.clientX - r.left) / r.width, 0, 1) * this.length();
    };
    const tip = (e) => {
      if (!this.length()) return;
      const t = $('waveTip');
      t.hidden = false;
      t.textContent = clock(timeAt(e));
      const r = wave.getBoundingClientRect();
      t.style.transform = `translateX(${clamp(e.clientX - r.left - t.offsetWidth / 2, 0, r.width - t.offsetWidth)}px)`;
    };
    wave.addEventListener('pointermove', tip);
    wave.addEventListener('pointerleave', () => ($('waveTip').hidden = true));
    drag(wave, (e) => {
      if (!this.enabled) return null;
      wave.focus({ preventScroll: true });
      const go = (m) => {
        this.dragging = timeAt(m);
        this.draw();
        $('now').textContent = clock(this.dragging);
      };
      go(e);
      return {
        move: go,
        end: () => {
          const t = this.dragging;
          this.dragging = null;
          this.seek(t);
        },
      };
    });
    wave.addEventListener('keydown', (e) => {
      const step = { ArrowLeft: -5, ArrowDown: -5, ArrowRight: 5, ArrowUp: 5 }[e.key];
      if (!step) return;
      e.preventDefault();
      e.stopPropagation();
      this.skip(step);
    });
    new ResizeObserver(() => this.draw()).observe(wave);
    new MutationObserver(() => this.draw()).observe(document.documentElement, { attributeFilter: ['data-theme'] });
  }

  // --- Recording ---

  open(rec) {
    this.close();
    this.rec = rec;
    this.compat = false;
    this.shownSec = Math.floor(this.places[rec.id] ?? 0);
    $('now').textContent = clock(this.shownSec);
    this.setPeaks(rec.peaks);
    this.sync(rec);
    if (rec.source_exists) this.source();
  }

  close() {
    if (this.rec && media.currentTime > 0) this.savePlace(media.currentTime);
    this.rec = null;
    this.wanted = null;
    this.dragging = null;
    this.enabled = false;
    media.pause();
    media.removeAttribute('src');
    media.load();
    this.waiting(false);
    $('screen').hidden = true;
    $('videoBtn').hidden = true;
  }

  /** The details of the recording changed: length, presence of the file. */
  sync(rec) {
    if (!rec.source_exists && !media.paused) media.pause();
    const appeared = rec.source_exists && this.rec && !this.rec.source_exists;
    this.rec = rec;
    this.enabled = rec.source_exists && !this.failed;
    for (const b of [$('playBtn'), $('backward'), $('forward')]) b.disabled = !this.enabled;
    $('total').textContent = clock(this.length());
    $('wave').setAttribute('aria-valuemax', Math.round(this.length()));
    if (appeared) this.source();
    this.draw();
  }

  source() {
    this.failed = false;
    this.enabled = true;
    // A microphone recording grows: with a new length it is a new file.
    media.src = `/api/media/${this.rec.id}?v=${this.rec.total_secs ?? 0}${this.compat ? '&compat=1' : ''}`;
  }

  ready() {
    if (!this.rec) return;
    const place = this.wanted ?? this.places[this.rec.id];
    this.wanted = null;
    if (place) media.currentTime = Math.min(place, media.duration - 0.1);
    media.playbackRate = this.rate;
    this.waiting(false);
    const video = media.videoWidth > 0;
    if (video) document.documentElement.style.setProperty('--ratio', media.videoWidth / media.videoHeight);
    $('videoBtn').hidden = !video;
    $('screen').hidden = !video || !store.get('video', true);
    this.sync(this.rec);
    if (this.playWhenReady) this.play();
  }

  /** The browser engine cannot read this file: ask for a converted copy. */
  broken() {
    if (!this.rec || !media.getAttribute('src')) return;
    if (!this.compat) {
      this.compat = true;
      this.wanted ??= media.currentTime || null;
      this.waiting(true);
      this.source();
      return;
    }
    this.failed = true;
    this.waiting(false);
    this.sync(this.rec);
    toast(t('This file cannot be played. The text is available as usual'), { ms: 6000 });
  }

  length() {
    const known = this.rec?.total_secs || 0;
    return Number.isFinite(media.duration) && media.duration > 0 ? media.duration : known;
  }

  savePlace(secs) {
    if (!this.rec) return;
    delete this.places[this.rec.id];
    if (secs > 3) this.places[this.rec.id] = Math.round(secs * 10) / 10;
    for (const old of Object.keys(this.places).slice(0, -200)) delete this.places[old];
    store.set('places', this.places);
  }

  // --- Controls ---

  play() {
    this.playWhenReady = media.readyState < 1;
    if (this.playWhenReady) {
      this.waiting(true);
      return;
    }
    media.play().catch((e) => {
      if (e.name === 'NotAllowedError') toast(t('Press Play: the browser does not let sound start by itself'));
    });
  }

  toggle() {
    if (!this.enabled) return;
    if (this.playWhenReady) {
      this.playWhenReady = false;
      this.waiting(false);
    } else if (media.paused) this.play();
    else media.pause();
  }

  seek(secs, play = false) {
    if (!this.enabled) return;
    const t = clamp(secs, 0, Math.max(0, this.length() - 0.05));
    if (media.readyState < 1) this.wanted = t;
    else media.currentTime = t;
    if (play) this.play();
    this.draw();
  }

  skip(by) {
    this.seek((this.wanted ?? media.currentTime) + by);
  }

  setRate(rate) {
    this.rate = rate;
    media.defaultPlaybackRate = rate;
    media.playbackRate = rate;
    $('rateBtn').textContent = `${String(rate).replace('.', ',')}×`;
    store.set('rate', rate);
  }

  volume(v) {
    media.volume = v;
    media.muted = v === 0;
    setIcon($('volBtn'), v === 0 ? 'mute' : 'sound');
    store.set('volume', v);
  }

  toggleMute() {
    if (media.volume > 0 && !media.muted) {
      this.before = media.volume;
      this.volume(0);
    } else this.volume(this.before || 1);
  }

  volumeMenu(at) {
    const row = svg(`<label class="vol"><input type="range" min="0" max="1" step="0.02" aria-label="${t('Volume')}"></label>`);
    const range = row.firstElementChild;
    row.prepend(icon('sound'));
    range.value = media.volume;
    range.oninput = () => this.volume(+range.value);
    range.onkeydown = (e) => e.key.startsWith('Arrow') && e.stopPropagation();
    menu(at, [row]);
    range.focus();
  }

  screenWidth(px) {
    document.documentElement.style.setProperty('--screen', `${px}px`);
  }

  showScreen(on) {
    if (!media.videoWidth) return;
    $('screen').hidden = !on;
    store.set('video', on);
    const label = on ? t('Hide video') : t('Show video');
    $('videoBtn').title = `${label} (V)`;
    $('videoBtn').setAttribute('aria-label', label);
  }

  fullscreen() {
    if (document.fullscreenElement) document.exitFullscreen();
    else if (media.videoWidth) {
      this.showScreen(true);
      media.requestFullscreen();
    }
  }

  // --- Playback progress ---

  playing(on) {
    this.playWhenReady = false;
    setIcon($('playBtn'), on ? 'pause' : 'play');
    $('playBtn').setAttribute('aria-label', on ? t('Pause') : t('Play'));
    this.onState(on);
    if (on) this.loop();
    else {
      this.waiting(false);
      if (this.rec) this.savePlace(media.currentTime);
    }
  }

  waiting(on) {
    const b = $('playBtn');
    b.classList.toggle('wait', on);
    setIcon(b, on ? 'again' : media.paused ? 'play' : 'pause');
  }

  loop() {
    if (media.paused) return;
    this.tick(false);
    requestAnimationFrame(() => this.loop());
  }

  tick(jumped) {
    if (!this.rec) return;
    this.onTime(media.currentTime, jumped);
    const sec = Math.floor(media.currentTime);
    if (sec !== this.shownSec) {
      this.shownSec = sec;
      if (this.dragging == null) $('now').textContent = clock(sec);
      $('wave').setAttribute('aria-valuenow', sec);
      $('wave').setAttribute('aria-valuetext', clock(sec));
    }
    this.draw();
  }

  // --- Waveform ---

  setPeaks(hex) {
    this.peaks = (hex?.match(/../g) ?? []).map((b) => parseInt(b, 16) / 255);
    this.drawn = null;
    this.draw();
  }

  draw = perFrame(() => {
    const w = canvas.clientWidth;
    const h = canvas.clientHeight;
    if (!w) return;
    const scale = devicePixelRatio;
    const total = this.length();
    const pos = this.dragging ?? this.wanted ?? media.currentTime;
    const played = total ? Math.round((pos / total) * w * scale) / scale : 0;
    const theme = document.documentElement.dataset.theme;
    const key = `${w}|${h}|${scale}|${played}|${theme}|${this.enabled}|${this.peaks.length}`;
    if (key === this.drawn) return;
    this.drawn = key;

    if (canvas.width !== Math.round(w * scale) || canvas.height !== Math.round(h * scale)) {
      canvas.width = Math.round(w * scale);
      canvas.height = Math.round(h * scale);
    }
    pen.setTransform(scale, 0, 0, scale, 0, 0);
    pen.clearRect(0, 0, w, h);
    const css = getComputedStyle(document.documentElement);
    const n = Math.max(1, Math.floor((w + 2) / 5));
    const bars = new Path2D();
    for (let i = 0; i < n; i++) {
      const from = Math.floor((i / n) * this.peaks.length);
      const to = Math.max(from + 1, Math.floor(((i + 1) / n) * this.peaks.length));
      let peak = 0;
      for (let k = from; k < to; k++) peak = Math.max(peak, this.peaks[k] ?? 0);
      const bar = 3 + peak * (h - 9);
      bars.roundRect((i * w) / n, (h - bar) / 2, 3, bar, 1.5);
    }
    pen.fillStyle = css.getPropertyValue('--icon');
    pen.globalAlpha = this.enabled ? 0.5 : 0.25;
    pen.fill(bars);
    pen.globalAlpha = 1;
    if (played > 0) {
      pen.save();
      pen.beginPath();
      pen.rect(0, 0, played, h);
      pen.clip();
      pen.clearRect(0, 0, played, h);
      pen.fillStyle = css.getPropertyValue('--ink');
      pen.fill(bars);
      pen.restore();
    }
  });
}
