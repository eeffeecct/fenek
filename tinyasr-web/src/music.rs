//! Words in music.
//!
//! The speech detector was trained on talk: it often takes singing over a loud beat for music, although the
//! recognition model hears words there. So music is listened to in full, in overlapping windows of different
//! length, and one text is built from what was heard: words that match in several windows are trusted more.
//! Where there are no words, the model stays silent by itself.

use tinyasr::Word;

use crate::segment::SR;

/// Windows: length and step, s. Long ones give the model enough context, short ones help where the long ones are silent:
/// they are used only for the places where the long ones did not agree on the words.
pub const WINDOWS: [(f32, f32); 2] = [(18.0, 9.0), (6.0, 3.0)];
/// The same word differs in time between windows by no more than this, s.
const SAME_WORD: f32 = 0.8;
/// A place without words is worth attention from this length, s.
const GAP: f32 = 1.5;

/// What was heard in one window. Times are seconds from the start of the block.
pub struct Heard {
    pub from: f32,
    pub to: f32,
    /// Language and word.
    pub words: Vec<(usize, Word)>,
    /// Trust in the language used for listening: from 0 to 1.
    pub trust: f32,
    /// Stretches where what was heard is trusted without confirmation from other windows.
    pub certain: Vec<(f32, f32)>,
}

impl Heard {
    pub fn new(from: f32, to: f32, words: Vec<(usize, Word)>, trust: f32) -> Self {
        // The paragraph mark is removed; the word after it comes glued.
        let mut after_mark = false;
        let mut words: Vec<(usize, Word)> = words
            .into_iter()
            .filter_map(|(l, mut w)| {
                let mark = w.text.trim().is_empty();
                w.join &= !std::mem::replace(&mut after_mark, mark);
                (!mark).then_some((l, w))
            })
            .collect();
        // The model writes an ellipsis when the sound breaks off; here only the window breaks off.
        for (_, w) in &mut words {
            if let Some(cut) = w.text.strip_suffix("...") {
                w.text = cut.to_string();
            }
        }
        words.retain(|(_, w)| !w.text.is_empty());
        Self { from, to, words, trust, certain: Vec::new() }
    }

    fn is_certain(&self, w: &Word) -> bool {
        self.certain.iter().any(|&(from, to)| (from..to).contains(&mid(w)))
    }
}

pub fn plain(text: &str) -> String {
    text.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect()
}

fn mid(w: &Word) -> f32 {
    (w.start + w.end) / 2.0
}

/// For every word of every window: how many other windows heard the same and how many heard anything at all there.
fn support(heard: &[Heard]) -> Vec<Vec<(usize, usize)>> {
    let texts: Vec<Vec<String>> = heard.iter().map(|h| h.words.iter().map(|(_, w)| plain(&w.text)).collect()).collect();
    heard
        .iter()
        .enumerate()
        .map(|(i, h)| {
            h.words
                .iter()
                .zip(&texts[i])
                .map(|((_, w), text)| {
                    let at = mid(w);
                    let (mut same, mut any) = (0, 0);
                    for (k, other) in heard.iter().enumerate() {
                        if k == i || at < other.from + 0.3 || at > other.to - 0.3 {
                            continue;
                        }
                        let near = || other.words.iter().zip(&texts[k]).filter(|((_, o), _)| (mid(o) - at).abs() <= SAME_WORD);
                        any += usize::from(near().next().is_some());
                        same += usize::from(!text.is_empty() && near().any(|(_, t)| t == text));
                    }
                    (same, any)
                })
                .collect()
        })
        .collect()
}

/// Pauses between phrases where nothing sounds: seconds from the start of the block, within `core` (samples).
///
/// Music goes on between the lines of a song, while a speaker who stops talking leaves silence. So these pauses tell
/// talk that the splitter took for music from real music. Without a voice there is nothing to compare with: no pauses.
pub fn quiet_pauses(pcm: &[f32], utterances: &[(usize, usize)], core: (usize, usize)) -> Vec<(f32, f32)> {
    /// 96 ms, as in the splitter.
    const STEP: usize = SR * 96 / 1000;
    /// A pause is this much quieter than the voice, dB.
    const DROP: f32 = 15.0;
    /// The voice is measured by its louder part: a phrase also has quiet sounds and margins.
    const VOICE: f32 = 0.75;

    let levels = |from: usize, to: usize| pcm[from..to].chunks_exact(STEP).map(|c| 10.0 * (c.iter().map(|x| x * x).sum::<f32>() / STEP as f32 + 1e-10).log10());
    let at = |share: f32, mut levels: Vec<f32>| {
        levels.sort_by(f32::total_cmp);
        levels.get((levels.len().saturating_sub(1) as f32 * share) as usize).copied()
    };
    let Some(voice) = at(VOICE, utterances.iter().flat_map(|&(s, e)| levels(s, e)).collect()) else {
        return Vec::new();
    };
    let starts = utterances.iter().map(|u| u.0).chain([pcm.len()]);
    let ends = [0].into_iter().chain(utterances.iter().map(|u| u.1));
    ends.zip(starts)
        .map(|(from, to)| (from.max(core.0), to.min(core.1)))
        .filter(|&(from, to)| to.saturating_sub(from) as f32 > GAP * SR as f32)
        .filter(|&(from, to)| at(0.5, levels(from, to).collect()).is_some_and(|l| l < voice - DROP))
        .map(|(from, to)| (from as f32 / SR as f32, to as f32 / SR as f32))
        .collect()
}

/// Places in the stretch without trusted words: heard by two windows, or by one but confidently.
/// There is nothing to look for in the `quiet` pauses.
pub fn gaps(heard: &[Heard], quiet: &[(f32, f32)], from: f32, to: f32) -> Vec<(f32, f32)> {
    let mut agreed: Vec<(f32, f32)> = heard
        .iter()
        .zip(support(heard))
        .flat_map(|(h, s)| h.words.iter().zip(s).filter(|((_, w), (same, _))| *same > 0 || h.is_certain(w)).map(|((_, w), _)| (w.start, w.end)).collect::<Vec<_>>())
        .collect();
    agreed.extend(quiet);
    agreed.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut found = Vec::new();
    let mut at = from;
    for (s, e) in agreed {
        if s - at > GAP && s > from && at < to {
            found.push((at, s.min(to)));
        }
        at = at.max(e);
    }
    if to - at > GAP {
        found.push((at, to));
    }
    found
}

pub fn has_gaps(heard: &[Heard], quiet: &[(f32, f32)], from: f32, to: f32) -> bool {
    !gaps(heard, quiet, from, to).is_empty()
}

/// Cost of moving from window `a` to window `b`: before the move the words of the first are taken, after it of the second.
/// `left` and `right` are the words on both sides of the move in each window.
struct Side<'a> {
    left: Option<Spoken<'a>>,
    right: Option<Spoken<'a>>,
}

/// Language, word and its letters without punctuation.
type Spoken<'a> = (usize, &'a Word, &'a str);

fn switch_cost(a: &Side, b: &Side) -> f32 {
    const AGREED: f32 = 1.0;
    const CLEAN: f32 = 2.5;
    const TORN: f32 = 12.0;
    /// Change of language in the middle of a line and after a pause.
    const LANGUAGE: f32 = 3.0;
    const LANGUAGE_AFTER_PAUSE: f32 = 1.0;
    let same = |x: Option<Spoken>, y: Option<Spoken>| match (x, y) {
        (Some((_, v, s)), Some((_, w, t))) => s == t && (mid(v) - mid(w)).abs() <= SAME_WORD / 2.0,
        _ => false,
    };
    let language = match (a.left, b.right) {
        (Some((l, v, _)), Some((m, w, _))) if l != m => {
            if w.start - v.end > 0.7 { LANGUAGE_AFTER_PAUSE } else { LANGUAGE }
        }
        _ => 0.0,
    };
    // The windows agreed on a word nearby: the place of the move is the same.
    if same(a.left, b.left) || same(a.right, b.right) {
        return AGREED + language;
    }
    // Otherwise nothing is lost or doubled: dropped words of one window must not contradict those taken from the other.
    let last_end = a.left.map_or(f32::MIN, |(_, w, _)| w.end);
    let next_start = b.right.map_or(f32::MAX, |(_, w, _)| w.start);
    let dropped_before = b.left.map_or(f32::MIN, |(_, w, _)| w.end);
    let dropped_after = a.right.map_or(f32::MAX, |(_, w, _)| w.start);
    let clean = next_start - last_end >= 0.0 && dropped_before <= last_end + 0.3 && dropped_after >= next_start - 0.3;
    language + if clean { CLEAN } else { TORN }
}

/// Builds one text from what was heard: at every moment picks the window worth trusting and moves
/// from window to window between words.
pub fn stitch(heard: &[Heard]) -> Vec<(usize, Word)> {
    const CELL: f32 = 0.1;
    let end = heard.iter().map(|h| h.to).fold(0.0, f32::max);
    let n = (end / CELL) as usize + 1;
    let k = heard.len();
    if k == 0 {
        return Vec::new();
    }
    let cell = |t: f32| ((t.max(0.0) / CELL) as usize).min(n - 1);
    let support = support(heard);

    let mut value = vec![vec![0.0f32; n]; k];
    for (i, h) in heard.iter().enumerate() {
        for ((_, w), &(same, any)) in h.words.iter().zip(&support[i]) {
            let chars = plain(&w.text).chars().count().min(8) as f32;
            let agree = match (h.is_certain(w), any) {
                (true, _) => 1.0,
                (_, 0) => 0.25,
                _ => same as f32 / any as f32,
            };
            // A word at the edge of a window is often cut.
            let edge = if (h.from > 0.0 && w.start < h.from + 0.3) || (h.to < end && w.end > h.to - 0.3) { 0.3 } else { 1.0 };
            value[i][cell(mid(w))] += chars * (0.3 + 0.7 * agree) * edge * h.trust;
        }
    }
    let texts: Vec<Vec<String>> = heard.iter().map(|h| h.words.iter().map(|(_, w)| plain(&w.text)).collect()).collect();
    let side = |i: usize, c: usize| {
        let words = &heard[i].words;
        let at = words.partition_point(|(_, w)| cell(mid(w)) < c);
        let get = |j: usize| words.get(j).map(|(l, w)| (*l, w, texts[i][j].as_str()));
        Side { left: at.checked_sub(1).and_then(get), right: get(at) }
    };

    let live = |i: usize, c: usize| c >= cell(heard[i].from) && c <= cell(heard[i].to);
    let mut score: Vec<f32> = (0..k).map(|i| if live(i, 0) { value[i][0] } else { f32::MIN / 4.0 }).collect();
    let mut back = vec![vec![0u16; k]; n];
    for c in 1..n {
        let sides: Vec<Side> = (0..k).map(|i| side(i, c)).collect();
        let mut next = vec![f32::MIN / 4.0; k];
        for i in (0..k).filter(|&i| live(i, c)) {
            let (mut s, mut from) = (score[i], i);
            for j in (0..k).filter(|&j| j != i) {
                // No move costs less than one: a quick check first.
                if score[j] - 1.0 > s {
                    let switched = score[j] - switch_cost(&sides[j], &sides[i]);
                    if switched > s {
                        (s, from) = (switched, j);
                    }
                }
            }
            next[i] = s + value[i][c];
            back[c][i] = from as u16;
        }
        score = next;
    }

    let mut cur = (0..k).fold(0, |b, i| if score[i] > score[b] { i } else { b });
    let mut path = vec![cur; n];
    for c in (1..n).rev() {
        path[c] = cur;
        cur = back[c][cur] as usize;
    }
    path[0] = cur;

    let mut out: Vec<(usize, Word, usize)> = Vec::new();
    let mut c = 0;
    while c < n {
        let i = path[c];
        let to = (c..n).find(|&x| path[x] != i).unwrap_or(n);
        let mut part: Vec<(usize, Word, usize)> = heard[i]
            .words
            .iter()
            .zip(&support[i])
            .filter(|((_, w), _)| (c..to).contains(&cell(mid(w))))
            .map(|((l, w), s)| (*l, w.clone(), s.0 + usize::from(heard[i].is_certain(w))))
            .collect();
        let repeats = overlap(&out, &part);
        part.drain(..repeats);
        if let (Some((_, last, _)), Some((_, first, _))) = (out.last(), part.first_mut()) {
            // The model capitalises the first word of a window even if the window began in the middle of a line.
            let opens_window = heard[i].words.first().is_some_and(|(_, w)| w.start == first.start);
            if opens_window && first.start - last.end < 0.7 && !last.text.ends_with(['.', '?', '!']) {
                first.text = lower_first(&first.text);
            }
        }
        out.append(&mut part);
        c = to;
    }
    drop_stray(out)
}

/// The word in lower case; "I", "I'm" and abbreviations such as "USA" are left alone.
fn lower_first(word: &str) -> String {
    let mut chars = word.chars();
    match chars.next() {
        Some(c) if c.is_uppercase() && chars.clone().next().is_some_and(char::is_lowercase) => c.to_lowercase().chain(chars).collect(),
        _ => word.to_string(),
    }
}

/// How many words at the start of `next` already stand at the end of `done`: at a joint one word can get into both windows.
fn overlap(done: &[(usize, Word, usize)], next: &[(usize, Word, usize)]) -> usize {
    let same = |a: &Word, b: &Word| plain(&a.text) == plain(&b.text) && (mid(a) - mid(b)).abs() <= SAME_WORD;
    (1..=done.len().min(next.len()).min(5))
        .rev()
        .find(|&k| done[done.len() - k..].iter().zip(next).all(|(a, b)| same(&a.1, &b.1)))
        .unwrap_or(0)
}

/// Removes lonely words not confirmed by any other window: in music without words these are misheard.
fn drop_stray(words: Vec<(usize, Word, usize)>) -> Vec<(usize, Word)> {
    let mut out = Vec::with_capacity(words.len());
    let mut group: Vec<(usize, Word, usize)> = Vec::new();
    let mut flush = |group: &mut Vec<(usize, Word, usize)>| {
        if group.len() >= 4 || group.iter().any(|g| g.2 > 0) {
            out.extend(group.drain(..).map(|(l, w, _)| (l, w)));
        }
        group.clear();
    };
    for w in words {
        if group.last().is_some_and(|last| w.1.start - last.1.end > 1.5) {
            flush(&mut group);
        }
        group.push(w);
    }
    flush(&mut group);
    out
}

/// A speech detector that answers "speech" to any sound: a weights file built like Silero VAD, but with
/// zeros instead of weights and a large bias at the output. The library cannot work without a detector.
pub fn always_speech_vad() -> Vec<u8> {
    fn varint(mut n: usize, out: &mut Vec<u8>) {
        while n > 127 {
            out.push(n as u8 | 128);
            n >>= 7;
        }
        out.push(n as u8);
    }
    fn field(num: u8, body: &[u8], out: &mut Vec<u8>) {
        out.push(num << 3 | 2);
        varint(body.len(), out);
        out.extend_from_slice(body);
    }
    const H: usize = 128;
    const FLOAT: u8 = 1;
    let mut graph = Vec::new();
    let mut tensor = |name: &str, len: usize, value: f32| {
        // TensorProto: dimensions (1), type (2), name (8), data (9).
        let mut t = vec![1 << 3];
        varint(len, &mut t);
        t.extend([2 << 3, FLOAT]);
        field(8, format!("16k/{name}").as_bytes(), &mut t);
        field(9, &value.to_le_bytes().repeat(len), &mut t);
        field(5, &t, &mut graph);
    };
    tensor("stft.forward_basis_buffer", 258 * 256, 0.0);
    for (i, (cin, cout)) in [(129, H), (H, 64), (64, 64), (64, H)].into_iter().enumerate() {
        tensor(&format!("encoder.{i}.reparam_conv.weight"), cin * cout * 3, 0.0);
        tensor(&format!("encoder.{i}.reparam_conv.bias"), cout, 0.0);
    }
    for part in ["ih", "hh"] {
        tensor(&format!("decoder.rnn.weight_{part}"), 4 * H * H, 0.0);
        tensor(&format!("decoder.rnn.bias_{part}"), 4 * H, 0.0);
    }
    tensor("decoder.decoder.2.weight", H, 0.0);
    tensor("decoder.decoder.2.bias", 1, 30.0);
    let mut model = Vec::new();
    field(7, &graph, &mut model);
    model
}

#[cfg(test)]
mod tests {
    use super::*;
    use tinyasr::{Vad, VadState};

    /// Words of half a second each starting at `at`.
    fn line(at: f32, text: &str) -> Vec<(usize, Word)> {
        text.split(' ')
            .enumerate()
            .map(|(i, t)| {
                let start = at + i as f32 * 0.5;
                (0, Word { text: t.to_string(), start, end: start + 0.4, join: false })
            })
            .collect()
    }

    fn text(words: &[(usize, Word)]) -> String {
        words.iter().map(|(_, w)| w.text.as_str()).collect::<Vec<_>>().join(" ")
    }

    #[test]
    fn always_speech_vad_says_yes_to_silence() {
        let vad = Vad::from_onnx(&always_speech_vad()).unwrap();
        assert!(vad.chunk(&mut VadState::new(), &[0.0; 512]) > 0.99);
        assert!(vad.chunk(&mut VadState::new(), &[0.3; 512]) > 0.99);
    }

    #[test]
    fn windows_are_joined_without_repeats() {
        let heard = [
            Heard::new(0.0, 6.0, line(3.0, "stop calling my phone would..."), 1.0),
            Heard::new(3.0, 12.0, line(4.0, "my phone would you leave me alone"), 1.0),
        ];
        assert_eq!(text(&stitch(&heard)), "stop calling my phone would you leave me alone");
    }

    #[test]
    fn a_line_continues_in_lower_case() {
        let heard = [
            Heard::new(0.0, 6.0, line(3.0, "Stop calling my phone"), 1.0),
            Heard::new(5.0, 12.0, line(5.6, "Would you leave me alone"), 1.0),
        ];
        assert_eq!(text(&stitch(&heard)), "Stop calling my phone would you leave me alone");
        assert_eq!(["I'm", "I", "USA", "Она", "love"].map(lower_first), ["I'm", "I", "USA", "она", "love"]);
    }

    #[test]
    fn repeated_lyrics_stay() {
        let heard = [
            Heard::new(0.0, 8.0, line(1.0, "fake love fake love"), 1.0),
            Heard::new(0.0, 12.0, line(1.0, "fake love fake love fake love"), 1.0),
        ];
        assert_eq!(text(&stitch(&heard)), "fake love fake love fake love");
    }

    #[test]
    fn agreed_words_win_over_a_lonely_version() {
        let heard = [
            Heard::new(0.0, 10.0, line(2.0, "a ship nobody else has heard"), 1.0),
            Heard::new(0.0, 12.0, line(2.0, "i am not from this planet"), 1.0),
            Heard::new(1.0, 11.0, line(2.0, "i am not from this planet"), 1.0),
        ];
        assert_eq!(text(&stitch(&heard)), "i am not from this planet");
    }

    #[test]
    fn two_versions_of_a_word_do_not_both_stay() {
        // The windows hear the end of the first line differently and move into each other on the second.
        let heard = [
            Heard::new(0.0, 6.0, line(1.0, "i got no time for the first i been"), 1.0),
            Heard::new(3.0, 12.0, line(3.5, "the forest i been collecting them bucks"), 1.0),
            Heard::new(0.0, 7.0, line(1.0, "i got no time for the first i been collecting"), 1.0),
        ];
        assert_eq!(text(&stitch(&heard)), "i got no time for the first i been collecting them bucks");
    }

    #[test]
    fn paragraph_marks_do_not_glue_words() {
        let mut words = line(0.0, "trucks. | I don't");
        words[1].1.text = "\n".into();
        words[2].1.join = true;
        let heard = Heard::new(0.0, 3.0, words, 1.0);
        assert_eq!(heard.words.iter().map(|(_, w)| w.join).collect::<Vec<_>>(), [false; 3]);
    }

    #[test]
    fn only_talk_has_quiet_pauses() {
        // A phrase of 3 s, a pause of 4 s, a phrase of 3 s; the sound in the pause has `rest` of the strength of the voice.
        let sound = |rest: f32| -> Vec<f32> {
            (0..10 * SR).map(|i| (i as f32 * 0.1).sin() * if (3 * SR..7 * SR).contains(&i) { 0.1 * rest } else { 0.1 }).collect()
        };
        let phrases = [(0, 3 * SR), (7 * SR, 10 * SR)];
        let all = (0, 10 * SR);
        assert_eq!(quiet_pauses(&sound(0.01), &phrases, all), [(3.0, 7.0)]);
        // Only the block's own part counts, and its short piece of the pause is not a pause.
        assert_eq!(quiet_pauses(&sound(0.01), &phrases, (5 * SR, 10 * SR)), [(5.0, 7.0)]);
        assert!(quiet_pauses(&sound(0.01), &phrases, (6 * SR, 10 * SR)).is_empty());
        // Music goes on between the lines, and without a voice it is not clear what is quiet.
        assert!(quiet_pauses(&sound(0.5), &phrases, all).is_empty());
        assert!(quiet_pauses(&sound(0.01), &[], all).is_empty());
    }

    #[test]
    fn stray_words_in_music_are_dropped() {
        let heard = [Heard::new(0.0, 12.0, line(5.0, "the mandate"), 1.0), Heard::new(0.0, 12.0, Vec::new(), 1.0)];
        assert!(stitch(&heard).is_empty());
        assert!(stitch(&[]).is_empty());
    }

    #[test]
    fn gaps_are_places_without_agreement() {
        let words = "one two three four five six seven eight nine ten";
        let both = [Heard::new(0.0, 6.0, line(0.5, words), 1.0), Heard::new(0.0, 7.0, line(0.5, words), 1.0)];
        assert!(!has_gaps(&both, &[], 0.0, 6.0));
        assert!(has_gaps(&both, &[], 0.0, 9.0));
        // Silence after the words is not a gap, unless something sounds after it.
        assert!(!has_gaps(&both, &[(5.5, 9.0)], 0.0, 9.0));
        assert_eq!(gaps(&both, &[(5.5, 9.0)], 0.0, 12.0), [(9.0, 12.0)]);
        let [mut alone, _] = both;
        assert!(has_gaps(std::slice::from_ref(&alone), &[], 0.0, 6.0));
        alone.certain = vec![(0.0, 6.0)];
        assert!(!has_gaps(&[alone], &[], 0.0, 6.0));
    }
}
