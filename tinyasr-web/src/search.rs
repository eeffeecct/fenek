//! Search across all transcripts at once.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use crate::storage::{HistoryRecord, HistorySummary};

const CONTEXT_CHARS: usize = 42;

/// Brings a letter to the form used for comparison. The length in bytes does not change, so match positions
/// are the same in the converted and the original text.
fn fold_char(c: char) -> char {
    let mut lower = c.to_lowercase();
    let low = match (lower.next(), lower.next()) {
        (Some(l), None) if l.len_utf8() == c.len_utf8() => l,
        _ => c,
    };
    if low == 'ё' { 'е' } else { low }
}

pub fn fold(text: &str) -> String {
    text.chars().map(fold_char).collect()
}

struct Doc {
    stamp: Stamp,
    text: String,
    folded: String,
    /// Where every word starts in the text and when it is spoken.
    words: Vec<(usize, f32)>,
}

/// Changes whenever the text does.
type Stamp = (usize, usize, u32, u32);

fn stamp(meta: &HistorySummary) -> Stamp {
    (meta.edits, meta.word_count, meta.processed_secs.to_bits(), meta.processing_secs.to_bits())
}

impl Doc {
    fn build(rec: &HistoryRecord) -> Self {
        let mut text = String::new();
        let mut words = Vec::with_capacity(rec.word_count);
        for w in rec.paragraphs.iter().flat_map(|p| &p.words) {
            if !w.join && !text.is_empty() {
                text.push(' ');
            }
            words.push((text.len(), w.start));
            text.push_str(&w.text);
        }
        Self { stamp: stamp(rec), folded: fold(&text), text, words }
    }

    fn find(&self, needle: &str) -> Option<Hit> {
        let at = self.folded.find(needle)?;
        let end = at + needle.len();
        let word = self.words.partition_point(|(pos, _)| *pos <= at).saturating_sub(1);
        let from = self.text[..at].char_indices().rev().take(CONTEXT_CHARS).last().map_or(at, |(i, _)| i);
        // A torn word at the start is not needed.
        let from = if from == 0 { 0 } else { self.text[from..at].find(' ').map_or(from, |i| from + i + 1) };
        let to = self.text[end..].char_indices().nth(CONTEXT_CHARS * 2).map_or(self.text.len(), |(i, _)| end + i);
        Some(Hit {
            count: self.folded.matches(needle).count(),
            secs: self.words.get(word).map_or(0.0, |w| w.1),
            before: format!("{}{}", if from > 0 { "…" } else { "" }, &self.text[from..at]),
            found: self.text[at..end].to_string(),
            after: format!("{}{}", &self.text[end..to], if to < self.text.len() { "…" } else { "" }),
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Hit {
    pub count: usize,
    /// When the first match is spoken.
    pub secs: f32,
    pub before: String,
    pub found: String,
    pub after: String,
}

/// Transcripts already prepared for search. Filled on the first search.
#[derive(Default)]
pub struct SearchIndex(Mutex<HashMap<String, Arc<Doc>>>);

impl SearchIndex {
    pub fn search(
        &self,
        query: &str,
        list: &[HistorySummary],
        load: impl Fn(&str) -> Option<HistoryRecord>,
    ) -> Vec<(String, Hit)> {
        let needle = fold(&query.split_whitespace().collect::<Vec<_>>().join(" "));
        if needle.is_empty() {
            return Vec::new();
        }
        let mut cache = self.0.lock().unwrap_or_else(|e| e.into_inner());
        cache.retain(|id, _| list.iter().any(|m| m.id == *id));
        let mut out = Vec::new();
        for meta in list.iter().filter(|m| m.word_count > 0) {
            let doc = match cache.get(&meta.id) {
                Some(doc) if doc.stamp == stamp(meta) => Arc::clone(doc),
                _ => {
                    let Some(rec) = load(&meta.id) else { continue };
                    let doc = Arc::new(Doc::build(&rec));
                    cache.insert(meta.id.clone(), Arc::clone(&doc));
                    doc
                }
            };
            if let Some(hit) = doc.find(&needle) {
                out.push((meta.id.clone(), hit));
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::{ParagraphItem, WordItem};

    #[test]
    fn finds_phrase_across_words_ignoring_case_and_yo() {
        let word = |text: &str, start: f32, join| WordItem { text: text.into(), start, end: start + 0.5, join };
        let mut rec = HistoryRecord {
            paragraphs: vec![ParagraphItem {
                words: vec![word("Идём", 0.0, false), word("дальше", 1.0, false), word(",", 1.5, true), word("ЕЩЁ", 2.0, false), word("дальше.", 3.0, false)],
                ..Default::default()
            }],
            ..Default::default()
        };
        rec.meta.id = "a".into();
        rec.refresh_counts();
        let list = [rec.meta.clone()];
        let index = SearchIndex::default();
        let find = |q: &str| index.search(q, &list, |_| Some(rec.clone()));

        let hits = find("  еще   ДАЛЬШЕ ");
        assert_eq!(hits.len(), 1);
        let hit = &hits[0].1;
        assert_eq!((hit.count, hit.secs), (1, 2.0));
        assert_eq!((hit.before.as_str(), hit.found.as_str(), hit.after.as_str()), ("Идём дальше, ", "ЕЩЁ дальше", "."));
        assert_eq!(find("дальше")[0].1.count, 2);
        assert!(find("нет такого").is_empty());
        assert!(find("  ").is_empty());
    }

    #[test]
    fn folding_never_shifts_bytes() {
        for text in ["Ёлка İstanbul ẞ ǅ", "ПРИВЕТ, World"] {
            let folded = fold(text);
            assert_eq!(folded.len(), text.len());
            assert!(text.char_indices().map(|(i, _)| i).eq(folded.char_indices().map(|(i, _)| i)));
        }
    }
}
