use std::fmt::Write as _;

use crate::storage::{HistoryRecord, ParagraphItem, WordItem};

pub fn join_words(words: &[WordItem]) -> String {
    let mut out = String::new();
    for (i, w) in words.iter().enumerate() {
        if i > 0 && !w.join {
            out.push(' ');
        }
        out.push_str(&w.text);
    }
    out
}

pub fn join_paragraphs(paragraphs: &[ParagraphItem]) -> String {
    let mut parts = Vec::new();
    for p in paragraphs {
        let joined = join_words(&p.words);
        let trimmed = joined.trim();
        if !trimmed.is_empty() {
            parts.push(trimmed.to_string());
        }
    }
    parts.join("\n\n")
}

pub fn to_txt(record: &HistoryRecord) -> String {
    join_paragraphs(&record.paragraphs)
}

/// Text with a timestamp before every paragraph.
pub fn to_timed_txt(record: &HistoryRecord) -> String {
    let mut out = String::new();
    for p in &record.paragraphs {
        let joined = join_words(&p.words);
        let text = joined.trim();
        if text.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        let secs = sanitize_sec(p.start).max(0.0) as u64;
        let _ = write!(out, "[{}:{:02}:{:02}] {text}", secs / 3600, secs / 60 % 60, secs % 60);
    }
    out
}

/// Splits the text into subtitle cues: start, end, text.
fn subtitle_cues(record: &HistoryRecord) -> Vec<(f32, f32, String)> {
    let mut cues: Vec<(f32, f32, String)> = Vec::new();
    let mut prev_end = 0.0_f32;

    for para in &record.paragraphs {
        if para.words.is_empty() {
            continue;
        }
        let mut cue_words: Vec<&WordItem> = Vec::new();
        let mut cue_text = String::new();
        let mut cue_raw_start = 0.0_f32;
        let mut cue_raw_end = 0.0_f32;

        for w in &para.words {
            if !cue_words.is_empty() && (w.start - cue_raw_end) >= 1.2 {
                push_clamped_cue(&mut cues, &mut prev_end, cue_raw_start, cue_raw_end, &cue_text);
                cue_words.clear();
                cue_text.clear();
            }

            if cue_words.is_empty() {
                cue_raw_start = w.start;
            } else if !w.join {
                cue_text.push(' ');
            }
            cue_text.push_str(&w.text);
            cue_raw_end = w.end;
            cue_words.push(w);

            let cue_dur = cue_raw_end - cue_raw_start;
            let char_count = cue_text.chars().count();
            if ends_sentence(&w.text) || cue_dur >= 6.0 || char_count >= 80 {
                push_clamped_cue(&mut cues, &mut prev_end, cue_raw_start, cue_raw_end, &cue_text);
                cue_words.clear();
                cue_text.clear();
            }
        }

        if !cue_words.is_empty() {
            push_clamped_cue(&mut cues, &mut prev_end, cue_raw_start, cue_raw_end, &cue_text);
        }
    }

    cues
}

pub fn to_srt(record: &HistoryRecord) -> String {
    let mut out = String::new();
    for (idx, (start, end, text)) in subtitle_cues(record).iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let _ = writeln!(
            out,
            "{}\n{} --> {}\n{text}",
            idx + 1,
            format_srt_timestamp(*start),
            format_srt_timestamp(*end),
        );
    }
    out
}

pub fn to_vtt(record: &HistoryRecord) -> String {
    let mut out = String::from("WEBVTT\n");
    for (start, end, text) in subtitle_cues(record) {
        let stamp = |t| format_srt_timestamp(t).replace(',', ".");
        // In VTT this is markup, not text.
        let text = text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
        let _ = write!(out, "\n{} --> {}\n{text}\n", stamp(start), stamp(end));
    }
    out
}

fn push_clamped_cue(
    cues: &mut Vec<(f32, f32, String)>,
    prev_end: &mut f32,
    raw_start: f32,
    raw_end: f32,
    text: &str,
) {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return;
    }
    let start = sanitize_sec(raw_start).max(*prev_end).max(0.0);
    let end = sanitize_sec(raw_end).max(start + 0.20);
    *prev_end = end;
    cues.push((start, end, trimmed.to_string()));
}

fn sanitize_sec(v: f32) -> f32 {
    if v.is_finite() { v } else { 0.0 }
}

fn ends_sentence(word: &str) -> bool {
    let trimmed = word.trim_end_matches(['"', '\'', '»', ')', ']', '”', '’']);
    trimmed.ends_with(['.', '?', '!', '…'])
}

pub fn format_srt_timestamp(secs: f32) -> String {
    let clamped = if secs.is_finite() && secs > 0.0 {
        secs as f64
    } else {
        0.0
    };
    let total_ms = (clamped * 1000.0).round() as u64;
    let ms = total_ms % 1000;
    let total_secs = total_ms / 1000;
    let s = total_secs % 60;
    let total_mins = total_secs / 60;
    let m = total_mins % 60;
    let h = total_mins / 60;
    format!("{h:02}:{m:02}:{s:02},{ms:03}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::HistorySummary;

    fn sample_record(paragraphs: Vec<ParagraphItem>) -> HistoryRecord {
        HistoryRecord {
            meta: HistorySummary {
                id: "20261228T194012Z_0001".to_string(),
                title: "sample.mp4".to_string(),
                created_at: "2026-12-28T19:40:12Z".to_string(),
                source_path: "sample.mp4".to_string(),
                source_kind: "local".to_string(),
                media_type: "video".to_string(),
                lang: "ru".to_string(),
                lang_mode: "auto".to_string(),
                lang_prob: Some(0.98),
                duration_secs: Some(15.0),
                processed_secs: 15.0,
                processing_secs: 1.5,
                speed_x: Some(10.0),
                status: "done".to_string(),
                error: None,
                ..Default::default()
            },
            paragraphs,
            ..Default::default()
        }
    }

    #[test]
    fn empty_record_produces_empty_exports() {
        let rec = sample_record(vec![]);
        assert_eq!(to_txt(&rec), "");
        assert_eq!(to_srt(&rec), "");

        let rec_empty_para = sample_record(vec![ParagraphItem {
            start: 0.0,
            end: 0.0,
            lang: None,
            words: vec![],
        }]);
        assert_eq!(to_txt(&rec_empty_para), "");
        assert_eq!(to_srt(&rec_empty_para), "");
    }

    #[test]
    fn txt_joins_words_and_paragraphs() {
        let rec = sample_record(vec![
            ParagraphItem {
                start: 0.2,
                end: 1.5,
                lang: None,
                words: vec![
                    WordItem {
                        text: "Привет".to_string(),
                        start: 0.2,
                        end: 0.6,
                        join: false,
                    },
                    WordItem {
                        text: ",".to_string(),
                        start: 0.6,
                        end: 0.7,
                        join: true,
                    },
                    WordItem {
                        text: "мир!".to_string(),
                        start: 0.8,
                        end: 1.5,
                        join: false,
                    },
                ],
            },
            ParagraphItem {
                start: 2.0,
                end: 3.0,
                lang: None,
                words: vec![WordItem {
                    text: "Второй абзац.".to_string(),
                    start: 2.0,
                    end: 3.0,
                    join: false,
                }],
            },
        ]);

        assert_eq!(to_txt(&rec), "Привет, мир!\n\nВторой абзац.");
    }

    #[test]
    fn srt_splits_cues_and_enforces_monotonic_min_duration() {
        let rec = sample_record(vec![ParagraphItem {
            start: 0.0,
            end: 10.0,
            lang: None,
            words: vec![
                // Very short burst (< 0.20s) ending sentence
                WordItem {
                    text: "Раз.".to_string(),
                    start: 0.05,
                    end: 0.10,
                    join: false,
                },
                // Next word overlaps raw_start < prev_end (0.25) -> clamped to 0.25..0.45
                WordItem {
                    text: "Два?".to_string(),
                    start: 0.12,
                    end: 0.18,
                    join: false,
                },
                // Gap >= 1.2s forces break before "Четыре"
                WordItem {
                    text: "Три".to_string(),
                    start: 1.00,
                    end: 1.20,
                    join: false,
                },
                WordItem {
                    text: "Четыре!".to_string(),
                    start: 2.50,
                    end: 3.00,
                    join: false,
                },
            ],
        }]);

        let srt = to_srt(&rec);
        let expected = "\
1
00:00:00,050 --> 00:00:00,250
Раз.

2
00:00:00,250 --> 00:00:00,450
Два?

3
00:00:01,000 --> 00:00:01,200
Три

4
00:00:02,500 --> 00:00:03,000
Четыре!
";
        assert_eq!(srt, expected);
    }

    #[test]
    fn srt_breaks_on_long_duration_and_char_count() {
        let mut words = Vec::new();
        for i in 0..15 {
            words.push(WordItem {
                text: format!("word{i:02}_long"),
                start: (i as f32) * 0.6,
                end: (i as f32) * 0.6 + 0.5,
                join: false,
            });
        }
        let rec = sample_record(vec![ParagraphItem {
            start: 0.0,
            end: 9.0,
            lang: None,
            words,
        }]);
        let srt = to_srt(&rec);
        assert!(srt.contains("\n1\n") || srt.starts_with("1\n"));
        assert!(srt.contains("\n2\n"));
    }

    #[test]
    fn timed_txt_and_vtt() {
        let word = |text: &str, start, end| WordItem { text: text.into(), start, end, join: false };
        let rec = sample_record(vec![
            ParagraphItem { start: 5.0, end: 6.0, lang: None, words: vec![word("Раз.", 5.0, 6.0)] },
            ParagraphItem { start: 3725.4, end: 3726.0, lang: None, words: vec![word("a<b", 3725.4, 3726.0)] },
        ]);
        assert_eq!(to_timed_txt(&rec), "[0:00:05] Раз.\n\n[1:02:05] a<b");
        assert_eq!(
            to_vtt(&rec),
            "WEBVTT\n\n00:00:05.000 --> 00:00:06.000\nРаз.\n\n01:02:05.400 --> 01:02:06.000\na&lt;b\n"
        );
    }
}
