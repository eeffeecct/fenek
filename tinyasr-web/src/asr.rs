//! Transcription of a recording of any length.
//!
//! One thread reads the sound and cuts it at pauses ([`crate::segment`]), several threads transcribe the
//! blocks independently, and the calling thread puts the result together strictly in order. The language is
//! chosen for every phrase, so Russian and English in one recording do not get in each other's way. Songs and
//! speech over music are transcribed differently: see [`crate::music`].

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, mpsc};
use std::thread;
use std::time::Instant;

use tinyasr::{DEFAULT_BEAM, Files, Models, Transcription, Vad, Word, lid};

use crate::config::Config;
use crate::ffmpeg::{PcmDecoder, PcmKillHandle, probe_media};
use crate::languages;
use crate::music::{self, Heard};
use crate::platform;
use crate::segment::{Block, Loudness, SR, Splitter};
use crate::storage::{ParagraphItem, WordItem};

/// Number of bars in the waveform on the seek bar.
pub const WAVE_BARS: usize = 240;
/// How much speech to listen to at the beginning to find the main language of the recording.
const ANCHOR_SAMPLES: usize = 20 * SR;
/// This many samples of one phrase are enough to detect its language.
const LID_SAMPLES: usize = 4 * SR;
/// Shorter phrases are not tested: the answer would be random, the neighbours suggest the language.
const LID_MIN_SAMPLES: usize = SR / 2;
/// Cost of switching the language inside a phrase: a single foreign word does not pay it off, a whole phrase does.
const SWITCH_COST: f32 = 1.6;
/// The same after a noticeable pause: another person usually answers there, so a short reply is enough.
const SWITCH_COST_AFTER_PAUSE: f32 = 0.45;
const READ_SAMPLES: usize = SR;

/// A recognition model with everything it needs to listen.
pub struct AsrEngine {
    pub models: Models,
    lid: Arc<lid::Model>,
    pub vad: Arc<Vad>,
    asr_path: PathBuf,
    vad_path: PathBuf,
    /// The same model without the speech detector, for music. Loaded when music is met for the first time.
    open: OnceLock<Result<Models, String>>,
}

fn not_loaded(path: &Path, why: impl std::fmt::Display) -> String {
    format!("Could not load the model: {}: {why}", path.display())
}

impl AsrEngine {
    pub fn load(cfg: &Config) -> Result<Self, String> {
        let asr_path = cfg.asr_model_path();
        let vad_path = cfg.vad_model_path();
        let lid_path = cfg.lid_model_path();
        let para_path = cfg.para_model_path();

        // One thread per block: eight independent blocks go noticeably faster
        // than one block split between eight threads.
        let mut models = Models::load_file(&asr_path, &vad_path).map_err(|e| not_loaded(&asr_path, e))?;
        if para_path.is_file() {
            models.set_para_file(Some(&para_path)).map_err(|e| not_loaded(&para_path, e))?;
        }

        let vad_bytes = fs::read(&vad_path).map_err(|e| not_loaded(&vad_path, e))?;
        let vad = Vad::from_onnx(&vad_bytes).map_err(|e| not_loaded(&vad_path, e))?;
        let lid = lid::Model::from_file(&lid_path).map_err(|e| not_loaded(&lid_path, e))?;

        Ok(Self { models, lid: Arc::new(lid), vad: Arc::new(vad), asr_path, vad_path, open: OnceLock::new() })
    }

    /// Another recognition model next to this one; the small helper models are shared.
    fn sibling(&self, asr_path: PathBuf, para_path: Option<&Path>, threads: usize) -> Result<Self, String> {
        let mut models = Models::load_file(&asr_path, &self.vad_path).map_err(|e| not_loaded(&asr_path, e))?;
        if let Some(para) = para_path.filter(|p| p.is_file()) {
            models.set_para_file(Some(para)).map_err(|e| not_loaded(para, e))?;
        }
        if threads > 1 {
            models.set_threads(threads);
        }
        Ok(Self {
            models,
            lid: Arc::clone(&self.lid),
            vad: Arc::clone(&self.vad),
            asr_path,
            vad_path: self.vad_path.clone(),
            open: OnceLock::new(),
        })
    }

    fn open_models(&self) -> Result<&Models, String> {
        self.open
            .get_or_init(|| {
                let asr = fs::read(&self.asr_path).map_err(|e| not_loaded(&self.asr_path, e))?;
                Models::load(Files { asr: &asr, vad: &music::always_speech_vad() }).map_err(|e| not_loaded(&self.asr_path, e))
            })
            .as_ref()
            .map_err(Clone::clone)
    }

    /// Probabilities of the `candidates` languages for a piece of speech.
    fn lang_probs(&self, pcm: &[f32], candidates: &[&str]) -> Vec<f32> {
        let all = self.lid.predict(pcm, lid::Mode::Fast);
        let limited = self.lid.restrict(&all, candidates);
        let names = self.lid.languages();
        candidates
            .iter()
            .map(|c| names.iter().position(|l| l == c).map_or(0.0, |i| limited[i]))
            .collect()
    }
}

/// The main model and at most one more: of another language or for the microphone.
pub struct Engines {
    cfg: Config,
    main: Arc<AsrEngine>,
    /// The last used model of another language.
    other: Mutex<Option<(&'static str, Arc<AsrEngine>)>>,
    /// The last used model for live speech: it spreads one phrase over several threads.
    live: Mutex<Option<(&'static str, Arc<AsrEngine>)>>,
}

impl Engines {
    /// Threads for live speech: enough to keep up with the speaker, and the rest of the computer stays free.
    const LIVE_THREADS: usize = 4;

    pub fn load(cfg: &Config) -> Result<Self, String> {
        Ok(Self { cfg: cfg.clone(), main: Arc::new(AsrEngine::load(cfg)?), other: Mutex::default(), live: Mutex::default() })
    }

    /// The model for a language mode ("auto", "ru", "de"…).
    pub fn for_files(&self, lang_mode: &str) -> Result<Arc<AsrEngine>, String> {
        match model_of(lang_mode) {
            languages::MAIN_MODEL => Ok(Arc::clone(&self.main)),
            model => self.cached(&self.other, model, 1),
        }
    }

    pub fn for_live(&self, lang_mode: &str) -> Result<Arc<AsrEngine>, String> {
        self.cached(&self.live, model_of(lang_mode), self.cfg.threads.clamp(1, Self::LIVE_THREADS))
    }

    fn cached(
        &self,
        place: &Mutex<Option<(&'static str, Arc<AsrEngine>)>>,
        model: &'static str,
        threads: usize,
    ) -> Result<Arc<AsrEngine>, String> {
        let mut place = place.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((name, engine)) = &*place
            && *name == model
        {
            return Ok(Arc::clone(engine));
        }
        *place = None; // free the memory before loading the next one
        languages::prepare_model(&self.cfg.models_dir, model)?;
        let path = self.cfg.models_dir.join(format!("{model}.tzf"));
        let engine = Arc::new(self.main.sibling(path, Some(&self.cfg.para_model_path()), threads)?);
        *place = Some((model, Arc::clone(&engine)));
        Ok(engine)
    }
}

fn model_of(lang_mode: &str) -> &'static str {
    languages::find(lang_mode).map_or(languages::MAIN_MODEL, |l| l.model)
}

/// The languages of a mode, or `None` if they have to be detected.
pub fn fixed_languages(lang_mode: &str) -> Option<Vec<&'static str>> {
    languages::find(lang_mode).map(|l| vec![l.code])
}

pub fn validate_lang_mode(raw: &str) -> Result<String, String> {
    let norm = raw.trim().to_ascii_lowercase();
    match norm.as_str() {
        "" | "auto" => Ok("auto".to_string()),
        "mixed" | "ru+en" | "en+ru" => Ok("mixed".to_string()),
        code => languages::find(code)
            .map(|l| l.code.to_string())
            .ok_or_else(|| format!("Unknown language: {code}, expected auto, ru, en or a code from /api/languages")),
    }
}

#[derive(Debug, Clone)]
pub struct NewWordDelta {
    pub para_idx: usize,
    pub para_start: f32,
    pub para_end: f32,
    pub para_lang: Option<String>,
    pub word: WordItem,
}

#[derive(Debug, Clone)]
pub struct AsrOutcome {
    pub lang: String,
    pub duration_secs: Option<f32>,
    pub processed_secs: f32,
    pub processing_secs: f32,
    pub speed_x: Option<f32>,
    pub peaks: Vec<u8>,
}

#[derive(Debug)]
pub enum AsrJobFailure {
    Cancelled,
    Failed(String),
}

/// How far the transcription has got.
#[derive(Debug, Clone, Default)]
pub struct Progress {
    pub processed_secs: f32,
    pub total_secs: Option<f32>,
    pub speed_x: Option<f32>,
    /// The new waveform if it has changed since the last time.
    pub peaks: Option<Vec<u8>>,
}

pub trait TranscriptionObserver: Sync {
    fn is_cancelled(&self) -> bool;
    fn set_ffmpeg_kill(&self, handle: Option<PcmKillHandle>);
    fn on_meta(&self, lang: &str, lang_prob: Option<f32>, media_type: &str, total_secs: Option<f32>);
    fn on_chunk(&self, new_words: &[NewWordDelta], progress: &Progress);
    fn on_progress(&self, progress: &Progress);
}

/// What to transcribe and where to start.
pub struct JobSpec<'a> {
    pub source: &'a Path,
    pub lang_mode: &'a str,
    /// The finished text when interrupted work is continued.
    pub done: &'a [ParagraphItem],
    pub resume_secs: f32,
    pub peaks: &'a [u8],
}

// --- Paragraphs ---

/// Groups words into paragraphs by language changes, pauses and ends of sentences.
#[derive(Default, Clone)]
pub struct ParagraphBuilder {
    count: usize,
    start: f32,
    end: f32,
    lang: Option<String>,
    chars: usize,
    sentence_ended: bool,
    break_next: bool,
}

impl ParagraphBuilder {
    /// Continues a finished text: new words start a new paragraph.
    pub fn resume(done: &[ParagraphItem]) -> Self {
        Self {
            count: done.len(),
            break_next: true,
            ..Self::default()
        }
    }

    pub fn push(&mut self, lang: &str, words: &[Word], offset_secs: f32, out: &mut Vec<NewWordDelta>) {
        let mut after_mark = true;
        for w in words {
            if w.text == "\n" || w.text == "\n\n" {
                self.break_next |= self.chars >= 120;
                after_mark = true;
                continue;
            }
            if w.text.is_empty() {
                continue;
            }
            let (start, end) = (w.start + offset_secs, w.end + offset_secs);
            let fresh = self.starts_paragraph(lang, start);
            // After a paragraph mark the word comes glued: put the space in place of the mark ourselves.
            let join = !std::mem::take(&mut after_mark) && w.join && !fresh;
            if fresh {
                self.count += 1;
                self.start = start;
                self.lang = Some(lang.to_string());
                self.chars = 0;
                self.break_next = false;
            }
            self.end = end;
            self.chars += w.text.chars().count() + usize::from(!join);
            self.sentence_ended = ends_sentence(&w.text);
            out.push(NewWordDelta {
                para_idx: self.count - 1,
                para_start: self.start,
                para_end: self.end,
                para_lang: self.lang.clone(),
                word: WordItem {
                    text: w.text.clone(),
                    start,
                    end,
                    join,
                },
            });
        }
    }

    fn starts_paragraph(&self, lang: &str, start: f32) -> bool {
        if self.count == 0 || self.lang.as_deref() != Some(lang) {
            return true;
        }
        let gap = start - self.end;
        if gap >= 4.0 || self.chars >= 1200 {
            return true;
        }
        self.sentence_ended
            && (self.break_next
                || (gap >= 1.5 && self.chars >= 80)
                || (gap >= 0.35 && self.chars >= 450)
                || self.chars >= 650)
    }
}

pub fn ends_sentence(word: &str) -> bool {
    word.trim_end_matches(['"', '\'', '»', ')', ']', '”', '’', '」'])
        .ends_with(['.', '?', '!', '…', '。', '？', '！', '।', '۔', '؟'])
}

// --- Choosing the language ---

/// The most plausible sequence of languages for the phrases of a block.
///
/// `probs[i]` are the probabilities of the candidates for phrase `i`, `weights[i]` is how far to trust them (grows with
/// the length of the phrase), `pauses[i]` is the silence before it in seconds. On a tie the first candidate wins, the main
/// language of the recording. A phrase without a score (weight 0) joins the neighbour separated by the shorter pause.
pub fn smooth_languages(probs: &[Vec<f32>], weights: &[f32], pauses: &[f32]) -> Vec<usize> {
    let Some(k) = probs.first().map(Vec::len).filter(|k| *k > 0) else {
        return Vec::new();
    };
    let emit = |i: usize, l: usize| {
        // What matters is how many times weaker a language is than the best one; beyond e⁻⁴ the difference is ignored.
        let best = probs[i].iter().copied().fold(1e-5, f32::max);
        weights[i] * (probs[i][l].max(1e-5) / best).ln().max(-4.0)
    };
    let switch = |i: usize| {
        let calm = ((pauses[i] - 0.1) / 0.6).clamp(0.0, 1.0);
        SWITCH_COST + (SWITCH_COST_AFTER_PAUSE - SWITCH_COST) * calm
    };
    let mut score: Vec<f32> = (0..k).map(|l| emit(0, l)).collect();
    let mut back: Vec<Vec<usize>> = Vec::with_capacity(probs.len());
    for i in 1..probs.len() {
        let mut next = Vec::with_capacity(k);
        let mut from = Vec::with_capacity(k);
        for l in 0..k {
            let cost = |p: usize| score[p] - if p == l { 0.0 } else { switch(i) };
            let best = (0..k).fold(l, |b, p| if cost(p) > cost(b) { p } else { b });
            next.push(cost(best) + emit(i, l));
            from.push(best);
        }
        score = next;
        back.push(from);
    }
    let mut cur = (0..k).fold(0, |b, l| if score[l] > score[b] { l } else { b });
    let mut path = vec![cur];
    for from in back.iter().rev() {
        cur = from[cur];
        path.push(cur);
    }
    path.reverse();
    path
}

/// The middle of a piece, no longer than `max`.
fn middle(pcm: &[f32], max: usize) -> &[f32] {
    let skip = pcm.len().saturating_sub(max) / 2;
    &pcm[skip..(skip + max).min(pcm.len())]
}

/// Languages of the recording, the main one first, and how sure we are of it.
fn pick_languages(engine: &AsrEngine, blocks: &[Block]) -> (Vec<&'static str>, f32) {
    let mut sum = [0.0f32; languages::AUTO.len()];
    let mut heard = 0;
    for b in blocks {
        // In music the phrases of the detector cannot be trusted: listen to everything in a row.
        let pieces = if b.music { music_pieces(b.core) } else { b.utterances.clone() };
        for (s, e) in pieces {
            if heard >= ANCHOR_SAMPLES || e - s < LID_MIN_SAMPLES {
                continue;
            }
            let part = middle(&b.pcm[s..e], LID_SAMPLES * 2);
            for (acc, p) in sum.iter_mut().zip(engine.lang_probs(part, &languages::AUTO)) {
                *acc += p * part.len() as f32;
            }
            heard += part.len();
        }
    }
    let [ru, en] = sum.map(|v| v / heard.max(1) as f32);
    if en > ru { (vec!["en", "ru"], en) } else { (vec!["ru", "en"], ru) }
}

// --- Transcribing one block ---

/// Transcription threads that help each other.
///
/// A music block is large and splits into independent windows. If every thread were busy with a block of its own,
/// text would appear rarely and a lot at a time. So only a few of the earliest blocks are in work at once,
/// and the other threads take their windows.
#[derive(Default)]
struct Crew {
    /// How many threads are idle. Can be below zero: a helper is already taken, but its thread got a block of its own.
    idle: AtomicIsize,
    music: Mutex<MusicQueue>,
    turn: Condvar,
}

#[derive(Default)]
struct MusicQueue {
    active: usize,
    waiting: BTreeSet<usize>,
}

/// A place among the music blocks in work; it is released by itself, even after an error.
struct MusicTurn<'a>(&'a Crew);

impl Drop for MusicTurn<'_> {
    fn drop(&mut self) {
        self.0.music.lock().unwrap_or_else(|e| e.into_inner()).active -= 1;
        self.0.turn.notify_all();
    }
}

impl Crew {
    const MUSIC_AT_ONCE: usize = 2;

    /// Waits for the turn of music block `index`: lower numbers go first. Helps the others while waiting.
    fn music_turn(&self, index: usize) -> MusicTurn<'_> {
        self.idle.fetch_add(1, Ordering::Relaxed);
        let mut queue = self.music.lock().unwrap_or_else(|e| e.into_inner());
        queue.waiting.insert(index);
        while queue.active >= Self::MUSIC_AT_ONCE || queue.waiting.first() != Some(&index) {
            queue = self.turn.wait(queue).unwrap_or_else(|e| e.into_inner());
        }
        queue.waiting.remove(&index);
        queue.active += 1;
        drop(queue);
        self.turn.notify_all();
        self.idle.fetch_sub(1, Ordering::Relaxed);
        MusicTurn(self)
    }

    /// Takes no more than `most` idle threads.
    fn hire(&self, most: usize) -> usize {
        let most = most as isize;
        let take = |idle: isize| Some(idle - idle.clamp(0, most));
        self.idle.fetch_update(Ordering::Relaxed, Ordering::Relaxed, take).map_or(0, |before| before.clamp(0, most) as usize)
    }

    /// Runs `count` independent jobs and returns the results in order. Helpers are taken along the way:
    /// whoever becomes idle joins in, and is free for others as soon as it is done.
    fn run<T: Send>(&self, count: usize, work: impl Fn(usize) -> T + Sync) -> Vec<T> {
        let next = AtomicUsize::new(0);
        let done = Mutex::new(Vec::with_capacity(count));
        let one = || {
            let i = next.fetch_add(1, Ordering::Relaxed);
            if i < count {
                let result = work(i);
                done.lock().unwrap_or_else(|e| e.into_inner()).push((i, result));
            }
            i < count
        };
        thread::scope(|s| {
            loop {
                let left = count.saturating_sub(next.load(Ordering::Relaxed));
                for _ in 0..self.hire(left.saturating_sub(1)) {
                    s.spawn(|| {
                        platform::lower_thread_priority();
                        while one() {}
                        self.idle.fetch_add(1, Ordering::Relaxed);
                    });
                }
                if !one() {
                    break;
                }
            }
        });
        let mut done = done.into_inner().unwrap_or_else(|e| e.into_inner());
        done.sort_by_key(|d| d.0);
        done.into_iter().map(|d| d.1).collect()
    }
}

/// What to transcribe: number of the block, the block and the languages, the main one first.
type Task = (usize, Block, Vec<&'static str>);

struct BlockText {
    index: usize,
    end: usize,
    /// Start of the block in the stream (samples): the times of the words count from it.
    start: usize,
    /// Pieces in one language.
    runs: Vec<(&'static str, Vec<Word>)>,
}

fn transcribe_block(
    engine: &AsrEngine,
    index: usize,
    block: &Block,
    langs: &[&'static str],
    crew: &Crew,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<BlockText, AsrJobFailure> {
    let words = if block.music {
        match transcribe_talk(engine, block, langs, cancelled)? {
            Talk::Done(words) => words,
            talk => {
                let _turn = crew.music_turn(index);
                transcribe_music(engine, block, langs, talk, crew, cancelled)?
            }
        }
    } else {
        transcribe_speech(engine, block, langs, true, cancelled)?
    };
    let mut runs: Vec<(&'static str, Vec<Word>)> = Vec::new();
    for (l, w) in words {
        match runs.last_mut() {
            Some(last) if last.0 == langs[l] => last.1.push(w),
            _ => runs.push((langs[l], vec![w])),
        }
    }
    Ok(BlockText {
        index,
        end: block.end(),
        start: block.start,
        runs,
    })
}

/// Speech: a language for every phrase, then transcription in stretches of one language.
/// `again`: listen once more to the places where there is a voice but no words.
pub(crate) fn transcribe_speech(
    engine: &AsrEngine,
    block: &Block,
    langs: &[&'static str],
    again: bool,
    cancelled: &dyn Fn() -> bool,
) -> Result<Vec<(usize, Word)>, AsrJobFailure> {
    let labels: Vec<usize> = if langs.len() < 2 {
        vec![0; block.utterances.len()]
    } else {
        let even = vec![1.0 / langs.len() as f32; langs.len()];
        let mut probs = Vec::with_capacity(block.utterances.len());
        let mut weights = Vec::with_capacity(block.utterances.len());
        for &(s, e) in &block.utterances {
            if cancelled() {
                return Err(AsrJobFailure::Cancelled);
            }
            if e - s < LID_MIN_SAMPLES {
                probs.push(even.clone());
                weights.push(0.0);
                continue;
            }
            probs.push(engine.lang_probs(middle(&block.pcm[s..e], LID_SAMPLES), langs));
            weights.push(((e - s) as f32 / (3 * SR) as f32).min(1.0));
        }
        let ends = std::iter::once(0).chain(block.utterances.iter().map(|u| u.1));
        let pauses: Vec<f32> = block.utterances.iter().zip(ends).map(|(u, end)| u.0.saturating_sub(end) as f32 / SR as f32).collect();
        smooth_languages(&probs, &weights, &pauses)
    };

    let mut runs: Vec<(usize, usize, usize)> = Vec::new(); // (language, start, end)
    for (&(s, e), &l) in block.utterances.iter().zip(&labels) {
        match runs.last_mut() {
            Some(last) if last.0 == l => last.2 = e,
            _ => runs.push((l, s, e)),
        }
    }
    // The model needs silence at the edges of a block to understand that the phrase is over.
    if let Some(first) = runs.first_mut() {
        first.1 = 0;
    }
    if let Some(last) = runs.last_mut() {
        last.2 = block.pcm.len();
    }
    // And between the stretches too: without silence before speech the model swallows the first short word.
    for i in 1..runs.len() {
        let middle = (runs[i - 1].2 + runs[i].1) / 2;
        runs[i - 1].2 = middle;
        runs[i].1 = middle;
    }

    let mut words: Vec<(usize, Word)> = Vec::new();
    for (l, s, e) in runs {
        words.extend(decode(&engine.models, DEFAULT_BEAM, block, langs[l], s, e, cancelled)?.into_iter().map(|w| (l, w)));
    }
    if !again {
        return Ok(words);
    }

    for spot in silent_spots(&block.utterances, &labels, &words) {
        if let Some((l, found)) = listen_again(engine, block, &spot, langs, &words, cancelled)? {
            let at = words.partition_point(|(_, w)| w.start < spot.from);
            words.splice(at..at, found.into_iter().map(|w| (l, w)));
        }
    }
    Ok(words)
}

/// Transcribes a stretch of a block in one language. The times of the words count from the start of the block.
fn decode(
    models: &Models,
    beam: usize,
    block: &Block,
    lang: &str,
    from: usize,
    to: usize,
    cancelled: &dyn Fn() -> bool,
) -> Result<Vec<Word>, AsrJobFailure> {
    let mut tr = Transcription::new(models, languages::own_code(lang), beam).map_err(AsrJobFailure::Failed)?;
    tr.push(&block.pcm[from..to]);
    tr.finish();
    let offset = from as f32 / SR as f32;
    let mut words = Vec::new();
    for piece in &mut tr {
        if cancelled() {
            return Err(AsrJobFailure::Cancelled);
        }
        words.extend(piece.into_iter().map(|w| Word {
            start: w.start + offset,
            end: w.end + offset,
            ..w
        }));
    }
    Ok(words)
}

// --- Music ---

/// Wide search decides to stay silent too often in singing: narrow search hears a third more words
/// and still writes nothing for music without singing.
const MUSIC_BEAM: usize = 1;

/// Pieces of 6 s used to detect the language of music.
fn music_pieces((from, to): (usize, usize)) -> Vec<(usize, usize)> {
    const PIECE: usize = 6 * SR;
    (from..to).step_by(PIECE).map(|s| (s, (s + PIECE).min(to))).collect()
}

/// What listening to a music block as ordinary speech gave.
enum Talk {
    /// It is talk, and there is nothing else to look for.
    Done(Vec<(usize, Word)>),
    /// There are also words the detector did not hear: what was heard without them and the quiet pauses.
    Partly(Heard, Vec<(f32, f32)>),
    /// It is music.
    No,
}

/// The splitter is wary and takes talk with an even voice or with noise for music. Music leaves no quiet pauses,
/// so a block that has them is transcribed as speech first: it takes several times less work. What sounds between
/// the phrases is checked once without the detector, in case somebody sings there.
fn transcribe_talk(
    engine: &AsrEngine,
    block: &Block,
    langs: &[&'static str],
    cancelled: &dyn Fn() -> bool,
) -> Result<Talk, AsrJobFailure> {
    /// This much silence in a block means talk, s. In songs it is met only at the very beginning or end.
    const SILENCE: f32 = 5.0;

    let quiet = music::quiet_pauses(&block.pcm, &block.utterances, block.core);
    if quiet.iter().map(|(from, to)| to - from).sum::<f32>() < SILENCE {
        return Ok(Talk::No);
    }
    let words = transcribe_speech(engine, block, langs, true, cancelled)?;
    let secs = |samples: usize| samples as f32 / SR as f32;
    let (core_from, core_to) = (secs(block.core.0), secs(block.core.1));
    let everywhere = (0.0, secs(block.pcm.len()));
    let heard = Heard { certain: vec![everywhere], ..Heard::new(everywhere.0, everywhere.1, words.clone(), 1.0) };
    let sample = |secs: f32| ((secs * SR as f32) as usize).min(block.pcm.len());
    for (from, to) in music::gaps(std::slice::from_ref(&heard), &quiet, core_from, core_to) {
        let open = engine.open_models().map_err(AsrJobFailure::Failed)?;
        for lang in langs {
            let found = decode(open, MUSIC_BEAM, block, lang, sample(from), sample(to), cancelled)?;
            if found.iter().any(|w| !w.text.trim().is_empty()) {
                return Ok(Talk::Partly(heard, quiet));
            }
        }
    }
    Ok(Talk::Done(words.into_iter().filter(|(_, w)| (core_from..core_to).contains(&((w.start + w.end) / 2.0))).collect()))
}

/// Listens to a block in windows of different length and builds one text from what was heard.
fn transcribe_music(
    engine: &AsrEngine,
    block: &Block,
    langs: &[&'static str],
    talk: Talk,
    crew: &Crew,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<Vec<(usize, Word)>, AsrJobFailure> {
    /// Languages this many times weaker than another are not tried: the model would start picking similar words.
    const HOPELESS: f32 = 0.25;
    /// Talk reaches this probability of a language, singing almost never does.
    const CLEAR_SPEECH: f32 = 0.7;

    let open = engine.open_models().map_err(AsrJobFailure::Failed)?;
    let secs = |samples: usize| samples as f32 / SR as f32;
    let (core_from, core_to) = (secs(block.core.0), secs(block.core.1));

    let ranges = music_pieces((0, block.pcm.len()));
    let probs = crew.run(ranges.len(), |i| {
        let (s, e) = ranges[i];
        if langs.len() < 2 || e - s < SR || cancelled() { vec![1.0; langs.len()] } else { engine.lang_probs(&block.pcm[s..e], langs) }
    });
    let pieces: Vec<((usize, usize), Vec<f32>)> = ranges.iter().copied().zip(probs).collect();
    // How plausible a language is in a window: judged by the piece where it is the strongest.
    let trust = |l: usize, from: usize, to: usize| {
        pieces
            .iter()
            .filter(|((s, e), _)| (*e).min(to).saturating_sub((*s).max(from)) >= 2 * SR)
            .map(|(_, p)| p[l] / p.iter().copied().fold(1e-5, f32::max))
            .fold(0.0, f32::max)
    };

    // The language is clear at once: this is talk over music or noise, not singing, so listen again only to the gaps.
    let certain: Vec<(f32, f32)> = pieces
        .iter()
        .filter(|(_, p)| langs.len() > 1 && p.iter().any(|p| *p >= CLEAR_SPEECH))
        .map(|((s, e), _)| (secs(*s), secs(*e)))
        .collect();
    // The ordinary path takes part too: where the detector hears the voice, it is often more accurate.
    let usual = || -> Result<Heard, AsrJobFailure> {
        let words = transcribe_speech(engine, block, langs, false, cancelled)?;
        Ok(Heard { certain: certain.clone(), ..Heard::new(0.0, secs(block.pcm.len()), words, 1.0) })
    };

    let mut heard: Vec<Heard> = Vec::new();
    let mut quiet = Vec::new();
    if let Talk::Partly(words, pauses) = talk {
        heard.push(words);
        quiet = pauses;
    } else if !certain.is_empty() {
        heard.push(usual()?);
    }
    for (length, step) in music::WINDOWS {
        let (length, step) = ((length * SR as f32) as usize, (step * SR as f32) as usize);
        // The grid of windows is shared by the whole recording, so that neighbouring blocks hear the same at the joint.
        let first = block.from().saturating_sub(length) / step * step;
        let mut tasks: Vec<Option<(usize, usize, usize, f32)>> = Vec::new();
        if heard.is_empty() {
            tasks.push(None); // the ordinary path, together with the first windows
        }
        for at in (first..block.end()).step_by(step) {
            let from = at.max(block.start) - block.start;
            let to = (at + length).saturating_sub(block.start).min(block.pcm.len());
            let useful = to.min(block.core.1).saturating_sub(from.max(block.core.0));
            if to <= from || useful < (3 * SR).min(block.core.1 - block.core.0) {
                continue;
            }
            if !music::has_gaps(&heard, &quiet, secs(from).max(core_from), secs(to).min(core_to)) {
                continue;
            }
            for l in 0..langs.len() {
                let trust = trust(l, from, to);
                if trust >= HOPELESS {
                    tasks.push(Some((l, from, to, trust)));
                }
            }
        }
        let found = crew.run(tasks.len(), |i| {
            if cancelled() {
                return Err(AsrJobFailure::Cancelled);
            }
            let Some((l, from, to, trust)) = tasks[i] else { return usual() };
            let words = decode(open, MUSIC_BEAM, block, langs[l], from, to, cancelled)?;
            Ok(Heard::new(secs(from), secs(to), words.into_iter().map(|w| (l, w)).collect(), 0.6 + 0.4 * trust))
        });
        for f in found {
            heard.push(f?);
        }
    }

    let mut words = music::stitch(&heard);
    words.retain(|(_, w)| (core_from..core_to).contains(&((w.start + w.end) / 2.0)));
    if let Some(en) = langs.iter().position(|l| *l == "en") {
        relabel_latin(&mut words, en);
    }
    Ok(words)
}

/// The Russian model often writes English lines in English: such pieces are labelled as English.
fn relabel_latin(words: &mut [(usize, Word)], en: usize) {
    let latin = |w: &Word| w.text.chars().find(|c| c.is_alphabetic()).map(|c| c.is_ascii());
    let mut at = 0;
    while at < words.len() {
        let end = (at..words.len()).find(|&i| latin(&words[i].1) == Some(false)).unwrap_or(words.len());
        if words[at..end].iter().filter(|(_, w)| latin(w) == Some(true)).count() >= 3 {
            for w in &mut words[at..end] {
                w.0 = en;
            }
        }
        at = end + 1;
    }
}

// --- Listening again ---
//
// A model given speech in another language usually just stays silent. This is most noticeable in songs:
// the language is hard to detect there and the phrases follow without pauses. So places where there is a voice
// but no words are listened to again, separately and in both languages.

/// A whole phrase without a single word: from this length it is worth listening to again, s.
const SILENT_PHRASE: f32 = 1.0;
/// A gap between words inside a phrase: a shorter one is often just a drawn-out word, s.
const SILENT_GAP: f32 = 2.0;

/// A place where there is a voice but no words: seconds from the start of the block and the language around it.
#[derive(Debug, PartialEq)]
struct SilentSpot {
    from: f32,
    to: f32,
    label: usize,
}

fn silent_spots(utterances: &[(usize, usize)], labels: &[usize], words: &[(usize, Word)]) -> Vec<SilentSpot> {
    let mut spots = Vec::new();
    for (&(s, e), &label) in utterances.iter().zip(labels) {
        let (start, end) = (s as f32 / SR as f32, e as f32 / SR as f32);
        let inside = |w: &&Word| w.end > start && w.start < end && !w.text.trim().is_empty();
        let mut from = start;
        let mut any = false;
        for w in words.iter().map(|(_, w)| w).filter(inside) {
            if w.start - from >= SILENT_GAP {
                spots.push(SilentSpot { from, to: w.start, label });
            }
            from = from.max(w.end);
            any = true;
        }
        if end - from >= if any { SILENT_GAP } else { SILENT_PHRASE } {
            spots.push(SilentSpot { from, to: end, label });
        }
    }
    spots
}

/// Listens to a place again in the suitable languages. `None`: there really are no words.
fn listen_again(
    engine: &AsrEngine,
    block: &Block,
    spot: &SilentSpot,
    langs: &[&'static str],
    words: &[(usize, Word)],
    cancelled: &dyn Fn() -> bool,
) -> Result<Option<(usize, Vec<Word>)>, AsrJobFailure> {
    /// Margins around the place, s. With the neighbouring words the model hears better, but sometimes they mislead it,
    /// so both options are tried.
    const MARGINS: [f32; 2] = [1.5, 0.25];

    let sample = |secs: f32| ((secs.max(0.0) * SR as f32) as usize).min(block.pcm.len());
    let probs = if langs.len() < 2 {
        vec![1.0; langs.len()]
    } else {
        engine.lang_probs(middle(&block.pcm[sample(spot.from)..sample(spot.to)], LID_SAMPLES), langs)
    };
    let at = words.partition_point(|(_, w)| w.start < spot.from);

    for l in langs_to_try(&probs, spot.label) {
        let mut best: Vec<Word> = Vec::new();
        for margin in MARGINS {
            let mut found = decode(&engine.models, DEFAULT_BEAM, block, langs[l], sample(spot.from - margin), sample(spot.to + margin), cancelled)?;
            found.retain(|w| {
                let mid = (w.start + w.end) / 2.0;
                !w.text.trim().is_empty() && mid > spot.from - 0.1 && mid < spot.to + 0.1
            });
            trim_repeats(&words[..at], &mut found, &words[at..]);
            let chars = |ws: &[Word]| ws.iter().map(|w| w.text.chars().count()).sum::<usize>();
            // The second option is taken only if it is noticeably fuller than the first.
            if chars(&found) * 4 > chars(&best) * 5 {
                best = found;
            }
        }
        // One or two words in the other language are more likely noise than speech.
        if best.len() >= if l == spot.label { 2 } else { 4 } {
            for w in &mut best {
                w.start = w.start.clamp(spot.from, spot.to);
                w.end = w.end.clamp(w.start, spot.to);
            }
            return Ok(Some((l, best)));
        }
    }
    Ok(None)
}

/// Languages worth trying for a place, starting with the likely one. A clearly wrong language is not tried:
/// on foreign speech the model readily invents words that sound similar.
fn langs_to_try(probs: &[f32], label: usize) -> Vec<usize> {
    let best = probs.iter().copied().fold(0.0, f32::max);
    let mut order: Vec<usize> = (0..probs.len())
        .filter(|&l| if l == label { probs[l] >= best * 0.3 } else { probs[l] >= probs[label] * 0.75 })
        .collect();
    order.sort_by(|&a, &b| probs[b].total_cmp(&probs[a]).then((a != label).cmp(&(b != label))));
    order
}

/// Removes words at the edges of what was found that are already nearby: the times of words are approximate,
/// and a neighbour may have got into the find a second time.
fn trim_repeats(before: &[(usize, Word)], found: &mut Vec<Word>, after: &[(usize, Word)]) {
    let plain = |t: &str| t.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect::<String>();
    let texts = |ws: &mut dyn Iterator<Item = &Word>| ws.map(|w| plain(&w.text)).filter(|t| !t.is_empty()).take(6).collect::<Vec<_>>();
    let mut left = texts(&mut before.iter().rev().map(|(_, w)| w));
    left.reverse();
    let right = texts(&mut after.iter().map(|(_, w)| w));

    let mine: Vec<String> = found.iter().map(|w| plain(&w.text)).collect();
    let head = (1..=left.len().min(mine.len())).rev().find(|&k| left[left.len() - k..] == mine[..k]).unwrap_or(0);
    let rest = &mine[head..];
    let tail = (1..=right.len().min(rest.len())).rev().find(|&k| right[..k] == rest[rest.len() - k..]).unwrap_or(0);
    found.truncate(found.len() - tail);
    found.drain(..head);
}

// --- The whole recording ---

enum Msg {
    Languages(Vec<&'static str>, Option<f32>),
    /// Speech up to this sample has been handed over, the total number of blocks, the waveform by seconds.
    Heard(usize, usize, Loudness),
    Text(Box<BlockText>),
    Failed(AsrJobFailure),
    /// Reading is finished: total samples.
    End(usize),
}

pub fn run_transcription_job(
    cfg: &Config,
    engine: &AsrEngine,
    spec: &JobSpec,
    observer: &dyn TranscriptionObserver,
) -> Result<AsrOutcome, AsrJobFailure> {
    let cancelled = || observer.is_cancelled();
    if cancelled() {
        return Err(AsrJobFailure::Cancelled);
    }

    let probe = probe_media(cfg, spec.source).map_err(AsrJobFailure::Failed)?;
    if !probe.has_audio {
        return Err(AsrJobFailure::Failed("The file has no audio track".to_string()));
    }
    let total_secs = probe.duration_secs;
    let offset = spec.resume_secs.max(0.0);

    let mut decoder = PcmDecoder::spawn(cfg, spec.source, offset).map_err(AsrJobFailure::Failed)?;
    let kill = decoder.kill_handle();
    observer.set_ffmpeg_kill(Some(kill.clone()));

    let started = Instant::now();
    let workers = cfg.threads.max(1);
    let stop = AtomicBool::new(false);
    let halted = || stop.load(Ordering::Relaxed) || observer.is_cancelled();

    let (task_tx, task_rx) = mpsc::sync_channel::<Task>(workers);
    let task_rx = Mutex::new(task_rx);
    let (msg_tx, msg_rx) = mpsc::channel::<Msg>();

    let crew = Crew::default();

    let result = thread::scope(|scope| {
        for _ in 0..workers {
            let msg_tx = msg_tx.clone();
            let (task_rx, halted, crew) = (&task_rx, &halted, &crew);
            scope.spawn(move || {
                platform::lower_thread_priority();
                loop {
                    crew.idle.fetch_add(1, Ordering::Relaxed);
                    let task = task_rx.lock().unwrap_or_else(|e| e.into_inner()).recv();
                    let Ok((index, block, langs)) = task else { break };
                    crew.idle.fetch_sub(1, Ordering::Relaxed);
                    if halted() {
                        continue; // read the queue to the end so as not to block the reading thread
                    }
                    let res = catch_unwind(AssertUnwindSafe(|| transcribe_block(engine, index, &block, &langs, crew, halted)));
                    let msg = match res {
                        Ok(Ok(text)) => Msg::Text(Box::new(text)),
                        Ok(Err(e)) => Msg::Failed(e),
                        Err(_) => Msg::Failed(AsrJobFailure::Failed("Internal recognition error".to_string())),
                    };
                    if msg_tx.send(msg).is_err() {
                        break;
                    }
                }
            });
        }

        {
            let halted = &halted;
            let decoder = &mut decoder;
            let lang_mode = spec.lang_mode;
            scope.spawn(move || {
                platform::lower_thread_priority();
                if let Err(e) = read_blocks(engine, decoder, lang_mode, offset > 0.0, &task_tx, &msg_tx, halted) {
                    let _ = msg_tx.send(Msg::Failed(e));
                }
            });
        }

        let r = collect(spec, &probe.media_type, total_secs, offset, started, msg_rx, observer);
        if r.is_err() {
            stop.store(true, Ordering::Relaxed);
            kill.kill();
        }
        r
    });
    observer.set_ffmpeg_kill(None);
    if cancelled() {
        return Err(AsrJobFailure::Cancelled);
    }
    result
}

/// Reads the sound, cuts it into blocks and hands them out to the transcription threads.
fn read_blocks(
    engine: &AsrEngine,
    decoder: &mut PcmDecoder,
    lang_mode: &str,
    resumed: bool,
    tasks: &mpsc::SyncSender<Task>,
    msgs: &mpsc::Sender<Msg>,
    halted: &dyn Fn() -> bool,
) -> Result<(), AsrJobFailure> {
    let mut langs = fixed_languages(lang_mode);
    if let Some(l) = &langs {
        let _ = msgs.send(Msg::Languages(l.clone(), None));
    }

    let mut seg = Splitter::new(&engine.vad);
    let mut loud = Loudness::default();
    let mut waiting: Vec<Block> = Vec::new();
    let mut total = 0usize;
    let mut sent = 0usize;
    let mut last_report = Instant::now();

    loop {
        if halted() {
            return Err(AsrJobFailure::Cancelled);
        }
        let chunk = decoder.read_samples(READ_SAMPLES).map_err(AsrJobFailure::Failed)?;
        let eof = chunk.is_none();
        match chunk {
            Some(pcm) => {
                total += pcm.len();
                loud.push(&pcm);
                seg.push(&pcm, &mut waiting);
            }
            None => {
                loud.finish();
                seg.finish(&mut waiting);
            }
        }

        if langs.is_none() {
            let speech: usize = waiting.iter().map(Block::speech_samples).sum();
            if speech >= ANCHOR_SAMPLES || eof {
                let (picked, prob) = pick_languages(engine, &waiting);
                let prob = (lang_mode == "auto").then_some(prob);
                let _ = msgs.send(Msg::Languages(picked.clone(), prob));
                langs = Some(picked);
            }
        }
        if let Some(l) = &langs {
            for block in waiting.drain(..) {
                if tasks.send((sent, block, l.clone())).is_err() {
                    return Err(AsrJobFailure::Cancelled);
                }
                sent += 1;
            }
        }

        if eof {
            break;
        }
        if last_report.elapsed().as_millis() >= 250 {
            last_report = Instant::now();
            let settled = waiting.first().map_or_else(|| seg.settled(), Block::from);
            let _ = msgs.send(Msg::Heard(settled, sent, loud.clone()));
        }
    }

    decoder.finish_and_check().map_err(AsrJobFailure::Failed)?;
    if total == 0 && !resumed {
        return Err(AsrJobFailure::Failed("No audio could be read from the file".to_string()));
    }
    let _ = msgs.send(Msg::Heard(total, sent, loud));
    let _ = msgs.send(Msg::End(total));
    Ok(())
}

/// Puts the blocks together in order and reports new words.
fn collect(
    spec: &JobSpec,
    media_type: &str,
    total_secs: Option<f32>,
    offset: f32,
    started: Instant,
    msgs: mpsc::Receiver<Msg>,
    observer: &dyn TranscriptionObserver,
) -> Result<AsrOutcome, AsrJobFailure> {
    let secs = |samples: usize| offset + samples as f32 / SR as f32;
    let speed = |pos: f32| compute_speed_x(pos - offset, started.elapsed().as_secs_f32());

    let mut builder = ParagraphBuilder::resume(spec.done);
    let mut spoken = LangShare::from_paragraphs(spec.done);
    let mut ready: BTreeMap<usize, Box<BlockText>> = BTreeMap::new();
    let mut next = 0usize;
    let mut sent = 0usize;
    let mut heard = 0usize;
    let mut position = offset;
    let mut peaks = spec.peaks.to_vec();
    let mut peaks_dirty = false;
    let mut main_lang = "ru";
    let mut decoded = None;

    while let Ok(msg) = msgs.recv() {
        if observer.is_cancelled() {
            return Err(AsrJobFailure::Cancelled);
        }
        match msg {
            Msg::Failed(e) => return Err(e),
            Msg::End(total) => decoded = Some(total),
            Msg::Languages(langs, prob) => {
                main_lang = langs[0];
                observer.on_meta(main_lang, prob, media_type, total_secs);
            }
            Msg::Heard(pos, count, loud) => {
                heard = pos;
                sent = count;
                if let Some(total) = total_secs {
                    let bars = resumed_bars(&loud, offset, total, spec.peaks);
                    peaks_dirty |= bars != peaks;
                    peaks = bars;
                }
            }
            Msg::Text(text) => {
                ready.insert(text.index, text);
            }
        }

        let mut deltas = Vec::new();
        while let Some(text) = ready.remove(&next) {
            next += 1;
            for (lang, words) in &text.runs {
                builder.push(lang, words, secs(text.start), &mut deltas);
            }
            position = position.max(secs(text.end));
        }
        // All blocks handed over are ready: after them there was only silence.
        if next == sent && decoded.is_none() {
            position = position.max(secs(heard));
        }
        spoken.add(&deltas);

        let progress = Progress {
            processed_secs: position,
            total_secs,
            speed_x: speed(position),
            peaks: std::mem::take(&mut peaks_dirty).then(|| peaks.clone()),
        };
        if deltas.is_empty() {
            observer.on_progress(&progress);
        } else {
            observer.on_chunk(&deltas, &progress);
        }
        if decoded.is_some() && next == sent {
            break;
        }
    }

    let Some(decoded) = decoded else {
        return Err(AsrJobFailure::Cancelled);
    };
    let end = secs(decoded);
    let processed_secs = total_secs.unwrap_or(end).max(end);
    let processing_secs = started.elapsed().as_secs_f32();
    if peaks.is_empty() {
        peaks = spec.peaks.to_vec();
    }
    Ok(AsrOutcome {
        lang: spoken.label(main_lang),
        duration_secs: total_secs.or(Some(end)),
        processed_secs,
        processing_secs,
        speed_x: compute_speed_x(processed_secs - offset, processing_secs),
        peaks,
    })
}

/// Waveform of the whole recording; the part counted before stopping is taken from the previous one.
fn resumed_bars(loud: &Loudness, offset: f32, total: f32, old: &[u8]) -> Vec<u8> {
    if offset <= 0.0 || offset >= total {
        return loud.bars(WAVE_BARS, total);
    }
    let split = ((offset / total) * WAVE_BARS as f32) as usize;
    let mut out: Vec<u8> = (0..split).map(|i| old.get(i).copied().unwrap_or(0)).collect();
    out.extend(loud.bars(WAVE_BARS - split, total - offset));
    out
}

/// How many words were spoken in each language.
#[derive(Default)]
pub struct LangShare(Vec<(String, usize)>);

impl LangShare {
    fn bump(&mut self, lang: Option<&str>, words: usize) {
        let Some(lang) = lang else { return };
        match self.0.iter_mut().find(|(l, _)| l == lang) {
            Some((_, n)) => *n += words,
            None => self.0.push((lang.to_string(), words)),
        }
    }

    pub fn from_paragraphs(done: &[ParagraphItem]) -> Self {
        let mut s = Self::default();
        for p in done {
            s.bump(p.lang.as_deref(), p.words.len());
        }
        s
    }

    pub fn add(&mut self, deltas: &[NewWordDelta]) {
        for d in deltas {
            self.bump(d.para_lang.as_deref(), 1);
        }
    }

    pub fn words_in(&self, lang: &str) -> usize {
        self.0.iter().find(|(l, _)| l == lang).map_or(0, |(_, n)| *n)
    }

    /// The language with the most words.
    pub fn main(&self) -> Option<&str> {
        self.0.iter().filter(|(_, n)| *n > 0).max_by_key(|(_, n)| *n).map(|(l, _)| l.as_str())
    }

    /// "ru", "en" or "ru+en": a language gets into the label if it has at least 2% of the words.
    pub fn label(&self, main: &str) -> String {
        let total: usize = self.0.iter().map(|(_, n)| n).sum();
        let mut used: Vec<&str> = self.0.iter().filter(|(_, n)| *n > 0 && n * 50 >= total).map(|(l, _)| l.as_str()).collect();
        // Russian first, then English: the label does not depend on who spoke first.
        used.sort_by_key(|l| languages::AUTO.iter().position(|a| a == l).unwrap_or(languages::AUTO.len()));
        if used.is_empty() { main.to_string() } else { used.join("+") }
    }
}

pub fn compute_speed_x(processed_secs: f32, elapsed_secs: f32) -> Option<f32> {
    (processed_secs.is_finite() && elapsed_secs.is_finite() && processed_secs > 0.05 && elapsed_secs > 0.05)
        .then(|| processed_secs / elapsed_secs)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn word(text: &str, start: f32, end: f32, join: bool) -> Word {
        Word { text: text.to_string(), start, end, join }
    }

    #[test]
    fn short_phrase_follows_the_smaller_pause() {
        let (ru, en, unknown) = (vec![0.95, 0.001], vec![0.001, 0.95], vec![0.5, 0.5]);
        // "…планировали." – pause – "Yes," "that is correct"
        let phrases = [ru.clone(), unknown, en];
        assert_eq!(smooth_languages(&phrases, &[1.0, 0.0, 1.0], &[0.0, 0.8, 0.1]), [0, 1, 1]);
        // "…ок, да?" – pause – "Sure"
        assert_eq!(smooth_languages(&phrases, &[1.0, 0.0, 1.0], &[0.0, 0.1, 0.8]), [0, 0, 1]);
    }

    #[test]
    fn short_reply_after_a_pause_switches_language() {
        let (ru, en) = (vec![0.9, 0.001], vec![0.02, 0.4]);
        // A reply of a little over a second: "No problem" between Russian phrases.
        let phrases = [ru.clone(), en, ru];
        assert_eq!(smooth_languages(&phrases, &[1.0, 0.4, 1.0], &[0.0, 0.9, 0.9]), [0, 1, 0]);
        // The same without pauses is a term inside Russian speech.
        assert_eq!(smooth_languages(&phrases, &[1.0, 0.4, 1.0], &[0.0, 0.1, 0.1]), [0, 0, 0]);
    }

    #[test]
    fn finds_places_with_voice_but_without_words() {
        let at = |secs: f32| (secs * SR as f32) as usize;
        let words = [(0, word("Да,", 0.2, 0.6, false)), (0, word("наверху.", 0.7, 1.5, false)), (0, word("Принципы", 5.0, 5.8, false))];
        // A gap inside a phrase, a short phrase without words (0.8 s) and a long one without words.
        let utterances = [(at(0.0), at(6.0)), (at(7.0), at(7.8)), (at(8.0), at(9.5))];
        let spots = silent_spots(&utterances, &[0, 0, 1], &words);
        assert_eq!(spots, [SilentSpot { from: 1.5, to: 5.0, label: 0 }, SilentSpot { from: 8.0, to: 9.5, label: 1 }]);
    }

    #[test]
    fn listens_again_only_in_plausible_languages() {
        // A song: the language is hardly detected, English is slightly more likely.
        assert_eq!(langs_to_try(&[0.043, 0.070], 0), [1, 0]);
        assert_eq!(langs_to_try(&[0.006, 0.006], 1), [1, 0]);
        // Russian speech: English is not tried, otherwise invented words would appear.
        assert_eq!(langs_to_try(&[0.810, 0.001], 0), [0]);
        assert_eq!(langs_to_try(&[0.065, 0.044], 0), [0]);
        // Clearly foreign speech inside the piece: the language of the piece is not tried.
        assert_eq!(langs_to_try(&[0.195, 0.002], 1), [0]);
    }

    #[test]
    fn found_words_do_not_repeat_their_neighbours() {
        let line = |t: &str| t.split(' ').map(|w| word(w, 0.0, 0.1, false)).collect::<Vec<_>>();
        let near = |t: &str| line(t).into_iter().map(|w| (0, w)).collect::<Vec<_>>();
        let mut found = line("Сказать прости. all my feelings Принципы внутри");
        trim_repeats(&near("им трудно сказать, прости"), &mut found, &near("принципы внутри меня"));
        assert_eq!(found, line("all my feelings"));

        let mut found = line("прости прости");
        trim_repeats(&near("прости"), &mut found, &near("прости"));
        assert!(found.is_empty());
    }

    #[test]
    fn crew_shares_work_and_returns_helpers() {
        let crew = Crew { idle: AtomicIsize::new(3), ..Crew::default() };
        assert_eq!(crew.run(20, |i| i * 2), (0..20).map(|i| i * 2).collect::<Vec<_>>());
        assert_eq!(crew.idle.load(Ordering::Relaxed), 3);
        let busy = Crew { idle: AtomicIsize::new(-1), ..Crew::default() };
        assert_eq!(busy.run(3, |i| i), [0, 1, 2]);
        assert!(busy.run(0, |i| i).is_empty());
        assert_eq!(busy.idle.load(Ordering::Relaxed), -1);
    }

    #[test]
    fn early_music_blocks_go_first() {
        let crew = Crew::default();
        let started = Mutex::new(Vec::new());
        let held: Vec<MusicTurn> = (0..Crew::MUSIC_AT_ONCE).map(|i| crew.music_turn(i)).collect();
        thread::scope(|s| {
            for index in [12, 11, 10] {
                let (crew, started) = (&crew, &started);
                s.spawn(move || {
                    let _turn = crew.music_turn(index);
                    started.lock().unwrap().push(index);
                    thread::sleep(std::time::Duration::from_millis(20));
                });
            }
            while crew.music.lock().unwrap().waiting.len() < 3 {
                thread::yield_now();
            }
            assert_eq!(crew.idle.load(Ordering::Relaxed), 3, "waiting threads can help");
            assert!(started.lock().unwrap().is_empty());
            // Free one place: blocks pass one at a time, starting with the earliest.
            let mut held = held;
            held.pop();
            while started.lock().unwrap().len() < 3 {
                thread::yield_now();
            }
        });
        assert_eq!(*started.lock().unwrap(), [10, 11, 12]);
        assert_eq!(crew.idle.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn english_lines_are_labelled_by_their_letters() {
        let mut words: Vec<(usize, Word)> =
            "Я наверху. Always fake love, 100 flex но не flow".split(' ').map(|t| (0, word(t, 0.0, 0.1, false))).collect();
        relabel_latin(&mut words, 1);
        assert_eq!(words.iter().map(|w| w.0).collect::<Vec<_>>(), [0, 0, 1, 1, 1, 1, 1, 0, 0, 0]);
    }

    #[test]
    fn validates_supported_lang_modes() {
        assert_eq!(validate_lang_mode("").unwrap(), "auto");
        assert_eq!(validate_lang_mode("RU+EN").unwrap(), "mixed");
        assert_eq!(validate_lang_mode(" RU ").unwrap(), "ru");
        assert_eq!(validate_lang_mode("Uk").unwrap(), "uk");
        assert_eq!(validate_lang_mode("DE").unwrap(), "de");
        assert_eq!(validate_lang_mode("sr-latn").unwrap(), "sr-Latn");
        assert!(validate_lang_mode("xx").is_err());
        assert!(validate_lang_mode("ru,en").is_err());
    }

    #[test]
    fn foreign_term_does_not_switch_language_but_a_phrase_does() {
        let (ru, en) = (vec![0.95, 0.05], vec![0.03, 0.97]);
        // A short insertion (weight 0.3) stays in the Russian text.
        assert_eq!(smooth_languages(&[ru.clone(), en.clone(), ru.clone()], &[1.0, 0.3, 1.0], &[0.1; 3]), [0, 0, 0]);
        // A full English phrase switches the language there and back.
        assert_eq!(smooth_languages(&[ru.clone(), en.clone(), ru.clone()], &[1.0, 1.0, 1.0], &[0.1; 3]), [0, 1, 0]);
        // A phrase without a score is decided by its neighbours.
        assert_eq!(smooth_languages(&[en.clone(), vec![0.5, 0.5], en], &[1.0, 0.0, 1.0], &[0.1; 3]), [1, 1, 1]);
        assert!(smooth_languages(&[], &[], &[]).is_empty());
    }

    #[test]
    fn paragraphs_break_on_language_pause_and_marker() {
        let mut b = ParagraphBuilder::default();
        let mut out = Vec::new();
        b.push("ru", &[word("Привет", 0.2, 0.6, false), word(",", 0.6, 0.6, true), word("мир.", 0.7, 1.0, false)], 1.0, &mut out);
        assert_eq!(out.len(), 3);
        assert!(out.iter().all(|d| d.para_idx == 0));
        assert!((out[0].word.start - 1.2).abs() < 1e-5);
        assert!(out[1].word.join);

        b.push("en", &[word("Hello.", 0.1, 0.5, true)], 3.0, &mut out);
        assert_eq!(out[3].para_idx, 1);
        assert!(!out[3].word.join, "the first word of a paragraph is not glued");

        b.push("en", &[word("Later.", 0.0, 0.5, false)], 9.0, &mut out);
        assert_eq!(out[4].para_idx, 2, "a long pause starts a new paragraph");
    }

    #[test]
    fn sentences_do_not_stick_together_at_a_skipped_mark() {
        let words = [word("делают.", 0.0, 0.5, false), word("\n", 0.5, 0.5, false), word("Есть", 0.6, 0.9, true), word("-то", 0.9, 1.0, true)];
        let mut out = Vec::new();
        ParagraphBuilder::default().push("ru", &words, 0.0, &mut out);
        assert_eq!(out.iter().map(|d| d.word.join).collect::<Vec<_>>(), [false, false, true]);
        assert!(out.iter().all(|d| d.para_idx == 0));
    }

    #[test]
    fn resumed_text_continues_in_a_new_paragraph() {
        let done = vec![ParagraphItem { start: 0.0, end: 1.0, lang: Some("ru".into()), words: vec![] }];
        let mut b = ParagraphBuilder::resume(&done);
        let mut out = Vec::new();
        b.push("ru", &[word("Дальше", 0.0, 0.4, false)], 1.2, &mut out);
        assert_eq!(out[0].para_idx, 1);
    }

    #[test]
    fn language_label_ignores_stray_words() {
        let share = |words: &[(&str, usize)]| LangShare(words.iter().map(|(l, n)| (l.to_string(), *n)).collect());
        assert_eq!(share(&[("ru", 100), ("en", 1)]).label("ru"), "ru");
        assert_eq!(share(&[("en", 10), ("ru", 90)]).label("ru"), "ru+en");
        assert_eq!(share(&[("de", 5)]).label("de"), "de");
        assert_eq!(share(&[]).label("en"), "en");
    }

    #[test]
    fn speed_guards_near_zero() {
        assert_eq!(compute_speed_x(0.0, 0.0), None);
        assert_eq!(compute_speed_x(2.0, 0.01), None);
        assert!((compute_speed_x(10.0, 2.0).unwrap() - 5.0).abs() < 1e-5);
    }
}
