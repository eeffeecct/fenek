//! Speech from the microphone, written down while the person is still talking.
//!
//! The sound is cut at pauses. A finished piece is transcribed for good, by the same rules as a file. The piece still
//! being spoken is transcribed again and again, and its text is shown as not final yet.

use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use tinyasr::Word;

use crate::asr::{AsrEngine, AsrJobFailure, LangShare, NewWordDelta, ParagraphBuilder, WAVE_BARS, transcribe_speech};
use crate::languages;
use crate::segment::{Block, LiveSplitter, Loudness, SR};
use crate::storage::ParagraphItem;

/// This much new sound is worth another look at the unfinished piece.
const LOOK_EVERY: usize = SR * 3 / 10;
/// The page sends sound all the time, even in silence. If it does not, it is gone.
const PAGE_IS_GONE: Duration = Duration::from_secs(15);
/// A word that ends closer than this to the end of the sound is still being spoken: half of it sounds like another word.
const UNFINISHED: f32 = 0.12;

pub trait LiveObserver {
    fn is_cancelled(&self) -> bool;
    /// Final words. `settled`: everything before this moment has been transcribed.
    fn on_text(&self, words: &[NewWordDelta], settled: f32, total: f32);
    /// Words of the unfinished piece; they replace the previous ones.
    fn on_partial(&self, words: &[NewWordDelta], total: f32);
}

/// What is being continued.
pub struct LiveSpec<'a> {
    /// `None`: tell Russian and English apart.
    pub langs: Option<Vec<&'static str>>,
    pub done: &'a [ParagraphItem],
    pub offset: f32,
    pub peaks: &'a [u8],
}

pub struct LiveOutcome {
    pub lang: String,
    pub total: f32,
    pub peaks: Vec<u8>,
}

/// Listens until the sender of the sound is dropped.
pub fn listen(
    engine: &AsrEngine,
    spec: &LiveSpec,
    sound: &Receiver<Vec<f32>>,
    observer: &dyn LiveObserver,
) -> Result<LiveOutcome, AsrJobFailure> {
    let cancelled = || observer.is_cancelled();
    let secs = |samples: usize| spec.offset + samples as f32 / SR as f32;
    let mut langs = spec.langs.clone().unwrap_or_else(|| languages::AUTO.to_vec());
    let mut spoken = LangShare::from_paragraphs(spec.done);
    let mut builder = ParagraphBuilder::resume(spec.done);
    let mut cutter = LiveSplitter::new(&engine.vad);
    let mut loud = Loudness::default();
    let mut blocks: Vec<Block> = Vec::new();
    let (mut total, mut seen) = (0usize, 0usize);
    let mut shown = false;
    let mut heard_at = Instant::now();
    let mut look_after = Instant::now();
    let mut ended = false;

    while !ended {
        let mut take = |pcm: Vec<f32>| {
            total += pcm.len();
            loud.push(&pcm);
            cutter.push(&pcm, &mut blocks);
        };
        match sound.recv_timeout(Duration::from_millis(100)) {
            Ok(pcm) => {
                take(pcm);
                sound.try_iter().for_each(take);
                heard_at = Instant::now();
            }
            Err(RecvTimeoutError::Timeout) => ended = heard_at.elapsed() > PAGE_IS_GONE,
            Err(RecvTimeoutError::Disconnected) => ended = true,
        }
        if cancelled() {
            return Err(AsrJobFailure::Cancelled);
        }
        if ended {
            loud.finish();
            cutter.finish(&mut blocks);
        }

        for block in blocks.drain(..) {
            let words = transcribe_speech(engine, &block, &langs, true, &cancelled)?;
            let mut deltas = Vec::new();
            add_words(&mut builder, &langs, words, secs(block.start), &mut deltas);
            spoken.add(&deltas);
            observer.on_text(&deltas, secs(block.end()), secs(total));
            shown = false;
            seen = 0;
            // The language used most is the first to be tried: it wins when a phrase is too short to tell.
            langs.sort_by_key(|l| std::cmp::Reverse(spoken.words_in(l)));
        }

        if !ended && total - seen >= LOOK_EVERY && Instant::now() >= look_after {
            seen = total;
            let began = Instant::now();
            let mut deltas = Vec::new();
            if let Some(block) = cutter.open() {
                let mut words = transcribe_speech(engine, &block, &langs, false, &cancelled)?;
                // The model marks a phrase that breaks off, but here only the sound has not arrived yet.
                if let Some(cut) = words.last().and_then(|(_, w)| w.text.strip_suffix("...")).map(str::to_string) {
                    words.last_mut().expect("just looked at it").1.text = cut;
                }
                if words.last().is_some_and(|(_, w)| w.end > block.pcm.len() as f32 / SR as f32 - UNFINISHED) {
                    words.pop();
                }
                add_words(&mut builder.clone(), &langs, words, secs(block.start), &mut deltas);
            }
            if shown || !deltas.is_empty() {
                observer.on_partial(&deltas, secs(total));
            }
            shown = !deltas.is_empty();
            // At least half of the time the processor rests, even on a slow computer.
            look_after = Instant::now() + began.elapsed();
        }
    }

    Ok(LiveOutcome {
        lang: spoken.label(langs[0]),
        total: secs(total),
        peaks: joined_bars(spec.peaks, spec.offset, &loud, secs(total)),
    })
}

fn add_words(
    builder: &mut ParagraphBuilder,
    langs: &[&'static str],
    words: Vec<(usize, Word)>,
    offset: f32,
    out: &mut Vec<NewWordDelta>,
) {
    for run in words.chunk_by(|a, b| a.0 == b.0) {
        let part: Vec<Word> = run.iter().map(|(_, w)| w.clone()).filter(|w| !w.text.is_empty()).collect();
        builder.push(langs[run[0].0], &part, offset, out);
    }
}

/// The waveform after adding to a recording: the old bars take the share of the old sound.
fn joined_bars(old: &[u8], old_secs: f32, loud: &Loudness, total: f32) -> Vec<u8> {
    let split = if old.is_empty() || total <= 0.0 { 0 } else { ((old_secs / total) * WAVE_BARS as f32).round() as usize };
    let split = split.min(WAVE_BARS);
    let mut out: Vec<u8> = (0..split)
        .map(|i| {
            let from = i * old.len() / split;
            let to = ((i + 1) * old.len() / split).max(from + 1).min(old.len());
            old[from..to].iter().copied().max().unwrap_or(0)
        })
        .collect();
    out.extend(loud.bars(WAVE_BARS - split, (total - old_secs).max(0.0)));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bars_of_an_extended_recording_keep_their_proportions() {
        let mut loud = Loudness::default();
        loud.push(&vec![0.5; SR * 30]);
        let bars = joined_bars(&[10; WAVE_BARS], 10.0, &loud, 40.0);
        assert_eq!(bars.len(), WAVE_BARS);
        assert!(bars[..WAVE_BARS / 4].iter().all(|b| *b == 10));
        assert!(bars[WAVE_BARS / 4..].iter().all(|b| *b == 255));
        assert_eq!(joined_bars(&[], 0.0, &loud, 30.0), loud.bars(WAVE_BARS, 30.0));
    }
}
