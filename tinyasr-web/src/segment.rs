//! Cutting a recording into blocks on the fly.
//!
//! Blocks are independent, so they can be transcribed in parallel, and memory does not depend on the length of
//! the file: only a few blocks are in work at once. Speech is cut in the middle of the longest pause near the
//! target length, so as not to tear words and phrases. The speech detector is not trusted with music: it goes
//! in solid blocks, see [`crate::music`].

use tinyasr::{Vad, VadState};

pub const SR: usize = 16_000;
/// Step of the speech detector (32 ms).
pub const CHUNK: usize = 512;

const VAD_ON: f32 = 0.5;
const VAD_OFF: f32 = 0.35;
/// Silence of this length separates phrases.
const MIN_PAUSE: usize = chunks(0.26);
/// Margins around a phrase, so as not to cut off the quiet start and end of a word.
const PAD: usize = chunks(0.2);
/// Silence left at the beginning and at the end of a block.
const EDGE: usize = chunks(0.5);
/// Longer phrases are split: this way the language is detected more often.
const MAX_UTTERANCE: usize = chunks(12.0);
/// The first blocks are short so that text appears at once; later ones are longer to give the model enough context.
const TARGETS: [f32; 5] = [8.0, 12.0, 18.0, 26.0, 36.0];
/// Live speech goes in short blocks: the unfinished one is transcribed again several times a second.
const LIVE_TARGET: f32 = 10.0;

const fn chunks(secs: f32) -> usize {
    (secs * SR as f32 / CHUNK as f32) as usize
}

/// A piece of the recording from pause to pause.
#[derive(Debug, Clone)]
pub struct Block {
    /// Position of the first sample from the start of the stream.
    pub start: usize,
    pub pcm: Vec<f32>,
    /// Phrases inside the block: `(start, end)` in samples from the start of the block.
    pub utterances: Vec<(usize, usize)>,
    /// The block's own part. Music has spare sound around it so that no words are lost at the joints.
    pub core: (usize, usize),
    pub music: bool,
}

impl Block {
    /// Start and end of its own part from the start of the stream.
    pub fn from(&self) -> usize {
        self.start + self.core.0
    }

    pub fn end(&self) -> usize {
        self.start + self.core.1
    }

    /// How much speech is here; for music this is unknown, so everything counts.
    pub fn speech_samples(&self) -> usize {
        if self.music {
            return self.core.1 - self.core.0;
        }
        self.utterances.iter().map(|(s, e)| e - s).sum()
    }
}

/// Cuts speech at pauses.
#[derive(Default)]
struct Segmenter {
    in_speech: bool,
    /// Sound not handed over yet; `base` is the position of its first sample in the stream.
    buf: Vec<f32>,
    base: usize,
    /// Probability of speech and the decision for every step of `buf`.
    probs: Vec<f32>,
    flags: Vec<bool>,
    first_speech: Option<usize>,
    last_speech: usize,
    /// Pauses inside speech: `(start, end)` in steps.
    pauses: Vec<(usize, usize)>,
    /// How many blocks have been handed over.
    count: usize,
    live: bool,
}

impl Segmenter {
    /// All speech up to this place has been handed over in blocks.
    fn settled(&self) -> usize {
        self.base + self.first_speech.map_or(self.flags.len(), |f| f.saturating_sub(EDGE)) * CHUNK
    }

    /// Takes whole steps of sound and the probability of speech in each.
    fn push(&mut self, pcm: &[f32], probs: &[f32], out: &mut Vec<Block>) {
        for (chunk, &p) in pcm.chunks_exact(CHUNK).zip(probs) {
            self.buf.extend_from_slice(chunk);
            self.hear(p);
            if let Some(cut) = self.cut_point() {
                self.emit(cut, out);
            }
        }
        self.drop_silence();
    }

    /// Hands over the rest; the speech that follows starts at sample `next`.
    fn finish(&mut self, next: usize, out: &mut Vec<Block>) {
        if self.first_speech.is_some() {
            self.emit(self.flags.len(), out);
        }
        *self = Self { base: next, count: self.count, live: self.live, ..Self::default() };
    }

    fn hear(&mut self, p: f32) {
        self.in_speech = p > VAD_ON || (self.in_speech && p > VAD_OFF);
        self.probs.push(p);
        self.flags.push(self.in_speech);
        self.note(self.flags.len() - 1);
    }

    /// Takes step `i` into account in the details about speech and pauses.
    fn note(&mut self, i: usize) {
        if !self.flags[i] {
            return;
        }
        if self.first_speech.is_none() {
            self.first_speech = Some(i);
        } else if i - self.last_speech > MIN_PAUSE {
            self.pauses.push((self.last_speech + 1, i));
        }
        self.last_speech = i;
    }

    /// The step at which it is time to cut, if it is.
    fn cut_point(&self) -> Option<usize> {
        let first = self.first_speech?;
        let n = self.flags.len();
        let begin = first.saturating_sub(EDGE);
        let len = n - begin;
        let target = chunks(if self.live { LIVE_TARGET } else { TARGETS[self.count.min(TARGETS.len() - 1)] });
        let quiet = n - 1 - self.last_speech;
        let after_speech = (self.last_speech + 1 + EDGE).min(n);

        if quiet >= chunks(4.0) || (quiet >= chunks(1.5) && len >= target / 2) {
            return Some(after_speech);
        }
        if quiet >= chunks(0.8) && len >= target * 6 / 10 {
            return Some(self.last_speech + 1 + quiet / 2);
        }
        if len < target * 14 / 10 {
            return None;
        }
        let from = begin + target * 4 / 10;
        if let Some(&(s, e)) = self
            .pauses
            .iter()
            .filter(|(s, _)| *s >= from)
            .max_by_key(|(s, e)| e - s)
        {
            return Some((s + e) / 2);
        }
        if len < target * 2 {
            return None;
        }
        // Solid speech without pauses: the quietest place in the second half.
        Some(quietest(&self.probs, begin + target, n))
    }

    fn emit(&mut self, cut: usize, out: &mut Vec<Block>) {
        let Some(block) = self.block(cut) else { return };
        self.count += 1;
        self.advance((block.end() - self.base) / CHUNK);
        out.push(block);
    }

    /// The speech collected so far, up to step `cut`.
    fn block(&self, cut: usize) -> Option<Block> {
        let first = self.first_speech?;
        let cut = cut.clamp(first + 1, self.flags.len());
        let begin = first.saturating_sub(EDGE);
        let utterances = utterances(&self.flags[begin..cut], &self.probs[begin..cut])
            .into_iter()
            .map(|(s, e)| (s * CHUNK, e * CHUNK))
            .collect();
        Some(Block {
            start: self.base + begin * CHUNK,
            pcm: self.buf[begin * CHUNK..cut * CHUNK].to_vec(),
            utterances,
            core: (0, (cut - begin) * CHUNK),
            music: false,
        })
    }

    /// Forgets the first `steps` steps and collects the details of the rest again.
    fn advance(&mut self, steps: usize) {
        self.buf.drain(..steps * CHUNK);
        self.probs.drain(..steps);
        self.flags.drain(..steps);
        self.base += steps * CHUNK;
        self.first_speech = None;
        self.last_speech = 0;
        self.pauses.clear();
        for i in 0..self.flags.len() {
            self.note(i);
        }
    }

    /// Silence before the first speech is not stored.
    fn drop_silence(&mut self) {
        if self.first_speech.is_none() && self.flags.len() > chunks(4.0) {
            self.advance(self.flags.len() - EDGE);
        }
    }
}

/// Cuts speech from the microphone. The piece that is still being spoken can be looked at before it is finished.
pub struct LiveSplitter<'v> {
    vad: &'v Vad,
    state: VadState,
    speech: Segmenter,
    /// Less than one step of the detector.
    rest: Vec<f32>,
}

impl<'v> LiveSplitter<'v> {
    pub fn new(vad: &'v Vad) -> Self {
        Self { vad, state: VadState::new(), speech: Segmenter { live: true, ..Segmenter::default() }, rest: Vec::new() }
    }

    pub fn push(&mut self, pcm: &[f32], out: &mut Vec<Block>) {
        self.rest.extend_from_slice(pcm);
        let whole = self.rest.len() / CHUNK * CHUNK;
        let ready: Vec<f32> = self.rest.drain(..whole).collect();
        let probs: Vec<f32> = ready.chunks_exact(CHUNK).map(|c| self.vad.chunk(&mut self.state, c)).collect();
        self.speech.push(&ready, &probs, out);
    }

    /// The unfinished piece, if anybody has spoken.
    pub fn open(&self) -> Option<Block> {
        self.speech.block(self.speech.flags.len())
    }

    pub fn finish(&mut self, out: &mut Vec<Block>) {
        if !self.rest.is_empty() {
            let pad = CHUNK - self.rest.len();
            self.push(&vec![0.0; pad], out);
        }
        self.speech.finish(0, out);
    }
}

/// The stretch for which we decide whether it is speech or music: 10 s.
const TILE: usize = chunks(10.0);
/// The decision is made over a window of this many stretches.
const TILES: usize = 3;
/// Spare sound around a music block.
const CONTEXT: usize = chunks(12.0);
/// Length of music blocks: the first is shorter so that text appears sooner.
const MUSIC_TARGETS: [usize; 2] = [chunks(16.0), chunks(36.0)];

/// Divides a recording into speech and music and cuts each in its own way.
pub struct Splitter<'v> {
    vad: &'v Vad,
    state: VadState,
    speech: Segmenter,
    /// Sound from step `base`; there may be an incomplete step at the end.
    pcm: Vec<f32>,
    base: usize,
    /// Probability of speech and loudness (dB) by steps.
    probs: Vec<f32>,
    levels: Vec<f32>,
    /// How many stretches have been sorted out.
    tiles: usize,
    /// The step where the music not handed over yet begins.
    music_from: Option<usize>,
    music_count: usize,
}

impl<'v> Splitter<'v> {
    pub fn new(vad: &'v Vad) -> Self {
        Self {
            vad,
            state: VadState::new(),
            speech: Segmenter::default(),
            pcm: Vec::new(),
            base: 0,
            probs: Vec::new(),
            levels: Vec::new(),
            tiles: 0,
            music_from: None,
            music_count: 0,
        }
    }

    /// Everything up to this sample has been handed over in blocks: it is safe to continue from here after a stop.
    pub fn settled(&self) -> usize {
        self.music_from.map_or_else(|| self.speech.settled(), |f| f * CHUNK)
    }

    pub fn push(&mut self, pcm: &[f32], out: &mut Vec<Block>) {
        self.pcm.extend_from_slice(pcm);
        while (self.probs.len() + 1) * CHUNK <= self.pcm.len() {
            let at = self.probs.len() * CHUNK;
            let chunk = &self.pcm[at..at + CHUNK];
            self.probs.push(self.vad.chunk(&mut self.state, chunk));
            self.levels.push(10.0 * (chunk.iter().map(|x| x * x).sum::<f32>() / CHUNK as f32 + 1e-10).log10());
        }
        while (self.tiles + TILES) * TILE <= self.heard() {
            self.sort_tile(self.tiles, out);
        }
    }

    pub fn finish(&mut self, out: &mut Vec<Block>) {
        let rem = self.pcm.len() % CHUNK;
        if rem != 0 {
            self.push(&vec![0.0; CHUNK - rem], out);
        }
        while self.tiles * TILE < self.heard() {
            // The last stretches lack sound ahead: take the last full window.
            let last_window = self.heard().div_ceil(TILE).saturating_sub(TILES);
            self.sort_tile(self.tiles.min(last_window), out);
        }
        match self.music_from.take() {
            Some(from) => self.emit_music(from, self.heard(), out),
            None => self.speech.finish(self.heard() * CHUNK, out),
        }
    }

    /// Total steps heard.
    fn heard(&self) -> usize {
        self.base + self.probs.len()
    }

    /// Sorts out the next stretch. `last_window` is the last window already heard completely for it.
    fn sort_tile(&mut self, last_window: usize, out: &mut Vec<Block>) {
        let tile = self.tiles;
        let (from, to) = (tile * TILE, ((tile + 1) * TILE).min(self.heard()));
        let music = (tile.saturating_sub(TILES - 1)..=last_window).any(|w| {
            let (a, b) = (w * TILE - self.base, ((w + TILES) * TILE).min(self.heard()) - self.base);
            sounds_like_music(&self.levels[a..b], &self.probs[a..b])
        });
        if music {
            if self.music_from.is_none() {
                self.speech.finish(from * CHUNK, out);
            }
            let start = *self.music_from.get_or_insert(from);
            if to - start >= MUSIC_TARGETS[self.music_count.min(1)] {
                let cut = quietest(&self.levels, to - TILE / 2 - self.base, to - self.base) + self.base;
                self.emit_music(start, cut, out);
                self.music_from = Some(cut);
            }
        } else {
            if let Some(start) = self.music_from.take() {
                self.emit_music(start, from, out);
                self.speech.finish(from * CHUNK, out);
            }
            let (a, b) = (from - self.base, to - self.base);
            self.speech.push(&self.pcm[a * CHUNK..b * CHUNK], &self.probs[a..b], out);
        }
        self.tiles += 1;
        self.forget(tile);
    }

    fn emit_music(&mut self, from: usize, to: usize, out: &mut Vec<Block>) {
        let silent = self.levels[from - self.base..to - self.base].iter().all(|l| *l < SILENCE);
        if from >= to || silent {
            return;
        }
        let start = from.saturating_sub(CONTEXT).max(self.base);
        let end = (to + CONTEXT).min(self.heard());
        let (a, b) = (start - self.base, end - self.base);
        let mut on = false;
        let flags: Vec<bool> = self.probs[a..b]
            .iter()
            .map(|&p| {
                on = p > VAD_ON || (on && p > VAD_OFF);
                on
            })
            .collect();
        out.push(Block {
            start: start * CHUNK,
            pcm: self.pcm[a * CHUNK..b * CHUNK].to_vec(),
            utterances: utterances(&flags, &self.probs[a..b]).into_iter().map(|(s, e)| (s * CHUNK, e * CHUNK)).collect(),
            core: ((from - start) * CHUNK, (to - start) * CHUNK),
            music: true,
        });
        self.music_count += 1;
    }

    /// Forgets sound no longer needed for the decision or as spare sound around a block.
    fn forget(&mut self, tile: usize) {
        let next = (tile + 1).saturating_sub(TILES - 1) * TILE;
        let keep = self.music_from.map_or(next, |f| f.min(next)).saturating_sub(CONTEXT);
        if keep > self.base + TILE {
            let steps = keep - self.base;
            self.pcm.drain(..steps * CHUNK);
            self.probs.drain(..steps);
            self.levels.drain(..steps);
            self.base = keep;
        }
    }
}

/// Anything quieter is silence, dB.
const SILENCE: f32 = -50.0;

/// Music sounds without dropping into silence, while in speech it is always quiet between words. The second sign:
/// it is loud, but the detector hears no voice.
fn sounds_like_music(levels: &[f32], probs: &[f32]) -> bool {
    /// Below this level we do not look for music: most likely it is microphone noise.
    const QUIET: f32 = -40.0;
    const SPREAD: f32 = 20.0;
    const DEAF: f32 = 0.3;

    // By 96 ms: a single step of 32 ms falls into the dips between beats.
    let steps: Vec<(f32, f32)> = levels
        .chunks_exact(3)
        .zip(probs.chunks_exact(3))
        .map(|(l, p)| {
            let power = l.iter().map(|x| 10f32.powf(x / 10.0)).sum::<f32>() / 3.0;
            (10.0 * power.log10(), p.iter().sum::<f32>() / 3.0)
        })
        .collect();
    if steps.is_empty() {
        return false;
    }
    let mut sorted: Vec<f32> = steps.iter().map(|s| s.0).collect();
    sorted.sort_by(f32::total_cmp);
    let at = |share: f32| sorted[((sorted.len() - 1) as f32 * share) as usize];
    let top = at(0.9);
    if top < QUIET {
        return false;
    }
    let loud = steps.iter().filter(|s| s.0 > (top - 20.0).max(SILENCE));
    let (all, deaf) = loud.fold((0, 0), |(n, d), s| (n + 1, d + usize::from(s.1 < 0.3)));
    top - at(0.1) < SPREAD || deaf as f32 > all as f32 * DEAF
}

/// The middle of the quietest place in `[from, to)`, smoothed over the neighbours.
fn quietest(probs: &[f32], from: usize, to: usize) -> usize {
    let score = |i: usize| {
        let (a, b) = (i.saturating_sub(2), (i + 3).min(probs.len()));
        probs[a..b].iter().sum::<f32>() / (b - a) as f32
    };
    (from..to)
        .min_by(|&a, &b| score(a).total_cmp(&score(b)))
        .unwrap_or(to)
}

/// Phrases between pauses, with margins; phrases that are too long are split at the quietest places.
fn utterances(flags: &[bool], probs: &[f32]) -> Vec<(usize, usize)> {
    let mut raw: Vec<(usize, usize)> = Vec::new();
    for (i, _) in flags.iter().enumerate().filter(|(_, f)| **f) {
        match raw.last_mut() {
            Some(last) if i - last.1 <= MIN_PAUSE => last.1 = i + 1,
            _ => raw.push((i, i + 1)),
        }
    }

    let mut out: Vec<(usize, usize)> = Vec::with_capacity(raw.len());
    for (k, &(s, e)) in raw.iter().enumerate() {
        let lo = if k == 0 { 0 } else { (raw[k - 1].1 + s) / 2 };
        let hi = raw.get(k + 1).map_or(flags.len(), |next| (e + next.0) / 2);
        let (mut s, e) = (s.saturating_sub(PAD).max(lo), (e + PAD).min(hi));
        while e - s > MAX_UTTERANCE {
            let cut = quietest(probs, s + MAX_UTTERANCE / 2, s + MAX_UTTERANCE);
            out.push((s, cut));
            s = cut;
        }
        out.push((s, e));
    }
    out
}

/// Loudness of the recording by seconds, for the waveform on the seek bar.
#[derive(Debug, Default, Clone)]
pub struct Loudness {
    secs: Vec<u8>,
    sum: f32,
    count: usize,
}

impl Loudness {
    pub fn push(&mut self, pcm: &[f32]) {
        let mut rest = pcm;
        while !rest.is_empty() {
            let take = rest.len().min(SR - self.count);
            self.sum += rest[..take].iter().map(|x| x * x).sum::<f32>();
            self.count += take;
            rest = &rest[take..];
            if self.count == SR {
                self.close();
            }
        }
    }

    fn close(&mut self) {
        if self.count == 0 {
            return;
        }
        let rms = (self.sum / self.count as f32).sqrt();
        // The root lifts quiet speech: on a linear scale the waveform comes out almost flat.
        self.secs.push(((rms * 2.0).min(1.0).sqrt() * 255.0) as u8);
        (self.sum, self.count) = (0.0, 0);
    }

    pub fn finish(&mut self) {
        self.close();
    }

    pub fn seconds(&self) -> usize {
        self.secs.len()
    }

    /// `n` bars for the whole length `total_secs`; what has not been heard yet is zeros.
    pub fn bars(&self, n: usize, total_secs: f32) -> Vec<u8> {
        let total = (total_secs.ceil() as usize).max(self.secs.len()).max(1);
        (0..n)
            .map(|i| {
                let a = i * total / n;
                let b = ((i + 1) * total / n).max(a + 1);
                let part = &self.secs[a.min(self.secs.len())..b.min(self.secs.len())];
                part.iter().copied().max().unwrap_or(0)
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flags(spec: &[(bool, f32)]) -> Vec<bool> {
        spec.iter()
            .flat_map(|&(f, secs)| std::iter::repeat_n(f, chunks(secs)))
            .collect()
    }

    fn probs(flags: &[bool]) -> Vec<f32> {
        flags.iter().map(|&f| if f { 0.9 } else { 0.1 }).collect()
    }

    #[test]
    fn phrases_are_split_at_pauses_and_never_overlap() {
        let f = flags(&[(false, 0.5), (true, 2.0), (false, 0.6), (true, 3.0), (false, 0.1), (true, 1.0)]);
        let u = utterances(&f, &probs(&f));
        assert_eq!(u.len(), 2, "a short pause of 0.1 s does not split a phrase: {u:?}");
        assert!(u[0].1 <= u[1].0);
        assert!(u[1].1 <= f.len());
    }

    #[test]
    fn long_phrase_is_split_without_losing_audio() {
        let f = flags(&[(true, 40.0)]);
        let u = utterances(&f, &probs(&f));
        assert!(u.len() >= 4);
        assert_eq!(u.first().unwrap().0, 0);
        assert_eq!(u.last().unwrap().1, f.len());
        assert!(u.windows(2).all(|w| w[0].1 == w[1].0));
        assert!(u.iter().all(|(s, e)| e - s <= MAX_UTTERANCE));
    }

    /// Loudness and voice by steps: `(dB, probability of speech, seconds)`.
    fn sound(parts: &[(f32, f32, f32)], repeat: usize) -> (Vec<f32>, Vec<f32>) {
        let one: Vec<(f32, f32)> = parts.iter().flat_map(|&(l, p, secs)| std::iter::repeat_n((l, p), chunks(secs))).collect();
        one.repeat(repeat).into_iter().unzip()
    }

    #[test]
    fn tells_music_from_speech() {
        let music = |parts: &[(f32, f32, f32)]| {
            let (levels, probs) = sound(parts, 6);
            sounds_like_music(&levels, &probs)
        };
        // Speech: quiet between phrases, the voice is heard.
        assert!(!music(&[(-25.0, 0.9, 3.0), (-58.0, 0.05, 1.0)]));
        // A song: no dips, even if the detector hears a voice.
        assert!(music(&[(-6.0, 0.8, 3.0), (-12.0, 0.4, 1.0)]));
        // Loud beats with pauses, the detector hears no voice.
        assert!(music(&[(-6.0, 0.02, 2.0), (-40.0, 0.0, 1.0)]));
        // Steady quiet noise and silence are not music.
        assert!(!music(&[(-55.0, 0.01, 3.0)]));
        assert!(!music(&[(-100.0, 0.0, 3.0)]));
        assert!(!sounds_like_music(&[], &[]));
    }

    #[test]
    fn music_blocks_cover_everything_once() {
        let vad = Vad::from_onnx(&crate::music::always_speech_vad()).unwrap();
        let mut s = Splitter::new(&vad);
        let mut out = Vec::new();
        let total = 125 * SR + 100;
        let wave: Vec<f32> = (0..total).map(|i| (i as f32 * 0.2).sin() * 0.3).collect();
        for part in wave.chunks(SR) {
            let before = s.settled();
            s.push(part, &mut out);
            assert!(s.settled() >= before);
            assert!(s.pcm.len() < 100 * SR, "sound does not pile up");
        }
        s.finish(&mut out);
        assert!(out.iter().all(|b| b.music));
        assert_eq!(out[0].from(), 0);
        assert!(out.windows(2).all(|w| w[0].end() == w[1].from()), "no gaps between blocks");
        assert_eq!(out.last().unwrap().end(), total.next_multiple_of(CHUNK));
        // There is spare sound on both sides, and the sound in the block is in its place.
        let b = &out[1];
        assert_eq!(b.core.0, CONTEXT * CHUNK);
        assert_eq!(b.pcm.len() - b.core.1, CONTEXT * CHUNK);
        assert_eq!(b.pcm[..], wave[b.start..b.start + b.pcm.len()]);
    }

    #[test]
    fn loudness_fills_bars_as_audio_arrives() {
        let mut l = Loudness::default();
        l.push(&vec![0.25; SR * 5]);
        let bars = l.bars(10, 10.0);
        assert!(bars[..5].iter().all(|&b| b > 0));
        assert!(bars[5..].iter().all(|&b| b == 0));
        assert_eq!(l.seconds(), 5);
    }
}
