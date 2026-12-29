//! Corrections made by hand: new text gets the times of the words it replaces.

use crate::export::join_words;
use crate::storage::{ParagraphItem, WordItem};

/// A bigger comparison is not worth the time: everything between the common beginning and end counts as replaced.
const MAX_CELLS: usize = 4_000_000;

/// A word of a text: its place in characters and whether it is written without a space before it.
#[derive(Debug, Clone, PartialEq)]
struct Token {
    text: String,
    from: usize,
    to: usize,
    join: bool,
}

/// Chinese and Japanese are written without spaces: every character is a word there.
fn stands_alone(c: char) -> bool {
    matches!(c, '\u{3040}'..='\u{30FF}' | '\u{3400}'..='\u{4DBF}' | '\u{4E00}'..='\u{9FFF}' | '\u{F900}'..='\u{FAFF}')
}

fn tokens(text: &str) -> Vec<Token> {
    let mut out: Vec<Token> = Vec::new();
    let mut before = ' ';
    for (at, c) in text.chars().enumerate() {
        if !c.is_whitespace() {
            let glued = !before.is_whitespace();
            if glued && !stands_alone(c) && !(stands_alone(before) && c.is_alphanumeric()) {
                let last = out.last_mut().expect("a character before this one is in a token");
                last.text.push(c);
                last.to = at + 1;
            } else {
                out.push(Token { text: c.to_string(), from: at, to: at + 1, join: glued });
            }
        }
        before = c;
    }
    out
}

/// Pairs of equal tokens, in order, as many as possible.
fn common(a: &[Token], b: &[Token]) -> Vec<(usize, usize)> {
    let head = a.iter().zip(b).take_while(|(x, y)| x.text == y.text).count();
    let rest = a.len().min(b.len()) - head;
    let tail = a.iter().rev().zip(b.iter().rev()).take(rest).take_while(|(x, y)| x.text == y.text).count();
    let (n, m) = (a.len() - head - tail, b.len() - head - tail);

    let mut pairs: Vec<(usize, usize)> = (0..head).map(|i| (i, i)).collect();
    if n * m <= MAX_CELLS {
        let same = |i: usize, j: usize| a[head + i].text == b[head + j].text;
        let mut best = vec![0u32; (n + 1) * (m + 1)];
        let at = |i: usize, j: usize| i * (m + 1) + j;
        for i in (0..n).rev() {
            for j in (0..m).rev() {
                best[at(i, j)] =
                    if same(i, j) { best[at(i + 1, j + 1)] + 1 } else { best[at(i + 1, j)].max(best[at(i, j + 1)]) };
            }
        }
        let (mut i, mut j) = (0, 0);
        while i < n && j < m {
            if same(i, j) {
                pairs.push((head + i, head + j));
                (i, j) = (i + 1, j + 1);
            } else if best[at(i + 1, j)] >= best[at(i, j + 1)] {
                i += 1;
            } else {
                j += 1;
            }
        }
    }
    pairs.extend((0..tail).map(|k| (a.len() - tail + k, b.len() - tail + k)));
    pairs
}

/// The paragraph with new text. `None` if the text is empty: the paragraph is to be removed.
pub fn retime(para: &ParagraphItem, text: &str) -> Option<ParagraphItem> {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let new = tokens(&text);
    if new.is_empty() {
        return None;
    }

    // When every character of the old text was spoken.
    let mut spoken: Vec<(f32, f32)> = Vec::new();
    for (i, w) in para.words.iter().enumerate() {
        if i > 0 && !w.join {
            spoken.push((w.start, w.start));
        }
        let n = w.text.chars().count();
        let step = (w.end - w.start) / n.max(1) as f32;
        spoken.extend((0..n).map(|k| (w.start + step * k as f32, w.start + step * (k + 1) as f32)));
    }
    let old = tokens(&join_words(&para.words));
    let began = |t: &Token| spoken[t.from].0;
    let ended = |t: &Token| spoken[t.to - 1].1;

    let mut words: Vec<WordItem> = Vec::with_capacity(new.len());
    let mut put = |t: &Token, start: f32, end: f32| {
        words.push(WordItem { text: t.text.clone(), start, end: end.max(start), join: t.join && t.from > 0 });
    };
    let (mut i, mut j) = (0, 0);
    let stop = [(old.len(), new.len())];
    for &(next_i, next_j) in common(&old, &new).iter().chain(&stop) {
        let (gone, come) = (&old[i..next_i], &new[j..next_j]);
        if gone.len() == come.len() {
            // A word for a word.
            for (g, c) in gone.iter().zip(come) {
                put(c, began(g), ended(g));
            }
        } else if !come.is_empty() {
            // Several words share the time of what they replaced or the pause where they were inserted.
            let from = gone.first().map(&began).unwrap_or_else(|| if i > 0 { ended(&old[i - 1]) } else { para.start });
            let to = gone.last().map(&ended).unwrap_or_else(|| old.get(next_i).map_or(para.end, &began)).max(from);
            let total: usize = come.iter().map(|t| t.to - t.from).sum();
            let mut passed = 0;
            let time = |chars: usize| from + (to - from) * chars as f32 / total as f32;
            for c in come {
                let start = time(passed);
                passed += c.to - c.from;
                put(c, start, time(passed));
            }
        }
        if next_i < old.len() && next_j < new.len() {
            put(&new[next_j], began(&old[next_i]), ended(&old[next_i]));
        }
        (i, j) = (next_i + 1, next_j + 1);
    }
    Some(ParagraphItem { words, ..para.clone() })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn para(words: &[(&str, f32, f32, bool)]) -> ParagraphItem {
        ParagraphItem {
            start: words[0].1,
            end: words[words.len() - 1].2,
            lang: Some("ru".into()),
            words: words.iter().map(|&(t, start, end, join)| WordItem { text: t.into(), start, end, join }).collect(),
        }
    }

    fn times(p: &ParagraphItem) -> Vec<(&str, f32, f32)> {
        p.words.iter().map(|w| (w.text.as_str(), (w.start * 100.0).round() / 100.0, (w.end * 100.0).round() / 100.0)).collect()
    }

    #[test]
    fn untouched_words_keep_their_times() {
        let p = para(&[("Логи", 1.0, 1.4, false), ("собирает", 1.5, 2.0, false), ("графана", 2.2, 2.8, false), (".", 2.8, 2.8, true)]);
        // One word for one word, with the punctuation glued to it.
        let fixed = retime(&p, "Логи собирает Grafana.").unwrap();
        assert_eq!(times(&fixed), [("Логи", 1.0, 1.4), ("собирает", 1.5, 2.0), ("Grafana.", 2.2, 2.8)]);
        // Removed and inserted words do not move the others.
        assert_eq!(times(&retime(&p, " Логи \n графана. ").unwrap()), [("Логи", 1.0, 1.4), ("графана.", 2.2, 2.8)]);
        let longer = retime(&p, "Логи у нас собирает графана.").unwrap();
        assert_eq!(times(&longer)[0], ("Логи", 1.0, 1.4));
        assert_eq!(times(&longer)[3], ("собирает", 1.5, 2.0));
        assert!(longer.words[1].start >= 1.4 && longer.words[2].end <= 1.5);
    }

    #[test]
    fn a_split_word_shares_its_time() {
        let p = para(&[("Айгульшарафутдинова", 10.0, 12.0, false), ("пришла", 12.1, 12.5, false)]);
        let fixed = retime(&p, "Айгуль Шарафутдинова пришла").unwrap();
        assert_eq!(fixed.words.len(), 3);
        assert_eq!((fixed.words[0].start, fixed.words[1].end), (10.0, 12.0));
        assert_eq!(fixed.words[0].end, fixed.words[1].start);
        assert_eq!(fixed.words[2].start, 12.1);
        assert_eq!(join_words(&fixed.words), "Айгуль Шарафутдинова пришла");
    }

    #[test]
    fn text_without_spaces_and_empty_text() {
        let p = para(&[("今", 0.0, 0.2, false), ("日", 0.2, 0.4, true), ("は", 0.4, 0.6, true), ("。", 0.6, 0.6, true)]);
        let fixed = retime(&p, "今晩は。").unwrap();
        assert_eq!(times(&fixed), [("今", 0.0, 0.2), ("晩", 0.2, 0.4), ("は。", 0.4, 0.6)]);
        assert_eq!(join_words(&fixed.words), "今晩は。");
        assert!(retime(&p, "  \n ").is_none());
    }

    #[test]
    fn everything_replaced_stays_inside_the_paragraph() {
        let p = para(&[("раз", 5.0, 5.5, false), ("два", 6.0, 6.5, false)]);
        let fixed = retime(&p, "совсем другой длинный текст").unwrap();
        assert!(fixed.words.iter().all(|w| w.start >= 5.0 && w.end <= 6.5 + 1e-4));
        assert!(fixed.words.windows(2).all(|w| w[0].end <= w[1].start + 1e-4));
    }
}
