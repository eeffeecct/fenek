//! Notes on a recording: the neural network reads the text part by part and writes down what matters.
//!
//! Everything is done by a model on this computer and takes minutes, so what is ready is saved after every
//! part and the work can be stopped and continued.

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::fs;
use std::hash::{BuildHasher, Hasher, RandomState};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use crate::asr::LangShare;
use crate::jobs::{JobError, JobManager, Notice};
use crate::json::{JsonValue, escape_json, parse_json, write_escaped_string};
use crate::lang;
use crate::llm::{self, Llm, LlmError, Question};
use crate::platform::KeepAwake;
use crate::storage::{HistoryRecord, StorageError, round3};

/// How much text the model reads at once, characters. With shorter parts the notes grow as long as the text itself.
const PART_CHARS: usize = 12_000;
/// A longer paragraph is given to the model in pieces, so that a topic can start in the middle of it.
const LINE_CHARS: usize = 900;
/// One topic for so many characters, no more than [`MAX_TOPICS`] in a part.
const TOPIC_CHARS: usize = 1200;
const MAX_TOPICS: usize = 4;
/// Even a short topic may hold a task, a number and a deadline: with two points one of them gets lost.
const MIN_POINTS: usize = 3;
const MAX_POINTS: usize = 4;
/// One point for so many characters: asked for more, the model fills them with what was never said.
const POINT_CHARS: usize = 80;
/// The summary is written from the finished notes; this much of them fits.
const BRIEF_CHARS: usize = 14_000;
/// Reading takes this share of the time of a part, writing takes the rest.
const READING: f32 = 0.5;
/// The time for the summary, in parts.
const BRIEF_PARTS: f32 = 0.35;
/// Too short a text has nothing to shorten, words.
pub const MIN_WORDS: usize = 60;

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Section {
    /// Where in the recording the topic starts, s.
    pub start: f32,
    pub title: String,
    pub points: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Notes {
    /// The main thing in a few sentences. Written last.
    pub brief: String,
    pub sections: Vec<Section>,
    /// Everything that was said before this moment has been read, s.
    pub upto: f32,
    pub done: bool,
    /// How many words and corrections the text had: if it is different now, the notes are out of date.
    pub words: usize,
    pub edits: usize,
    /// The language they are written in. Empty in the notes made before there was a choice.
    pub lang: String,
    /// How long the work took, s.
    pub spent: f32,
}

impl Notes {
    fn write_sections(sections: &[Section], out: &mut String) {
        out.push('[');
        for (i, s) in sections.iter().enumerate() {
            let _ = write!(out, "{}{{\"start\":{},\"title\":", if i > 0 { "," } else { "" }, round3(s.start));
            write_escaped_string(&s.title, out);
            out.push_str(",\"points\":[");
            for (j, p) in s.points.iter().enumerate() {
                if j > 0 {
                    out.push(',');
                }
                write_escaped_string(p, out);
            }
            out.push_str("]}");
        }
        out.push(']');
    }

    fn to_json(&self) -> String {
        let mut out = format!(
            "{{\"done\":{},\"upto\":{},\"words\":{},\"edits\":{},\"lang\":{},\"spent\":{},\"brief\":{},\"sections\":",
            self.done,
            round3(self.upto),
            self.words,
            self.edits,
            escape_json(&self.lang),
            round3(self.spent),
            escape_json(&self.brief)
        );
        Self::write_sections(&self.sections, &mut out);
        out.push('}');
        out
    }

    fn from_json(val: &JsonValue) -> Option<Self> {
        let count = |k: &str| val.get(k).and_then(JsonValue::as_u64).unwrap_or(0) as usize;
        let num = |k: &str| val.get(k).and_then(JsonValue::as_f32).unwrap_or(0.0);
        let text = |v: &JsonValue| v.as_str().map(str::to_string);
        let sections = val.get("sections")?.as_array()?.iter().filter_map(|s| {
            Some(Section {
                start: s.get("start")?.as_f32()?,
                title: text(s.get("title")?)?,
                points: s.get("points")?.as_array()?.iter().filter_map(text).collect(),
            })
        });
        Some(Self {
            brief: val.get("brief").and_then(text).unwrap_or_default(),
            sections: sections.collect(),
            upto: num("upto"),
            done: val.get("done").and_then(JsonValue::as_bool).unwrap_or(false),
            words: count("words"),
            edits: count("edits"),
            lang: val.get("lang").and_then(text).unwrap_or_default(),
            spent: num("spent"),
        })
    }
}

// --- Language ---

/// The language to write notes in by its code: "ru" or "en".
pub fn known(code: &str) -> Option<&'static str> {
    ["ru", "en"].into_iter().find(|l| *l == code)
}

/// The language most of the recording is in. If notes cannot be written in it, the language of the interface.
fn main_lang(rec: &HistoryRecord) -> &'static str {
    let share = LangShare::from_paragraphs(&rec.paragraphs);
    known(share.main().unwrap_or(&rec.lang)).unwrap_or_else(lang::current)
}

// --- What is said to the model ---

/// Said once more after the text: by then the model has forgotten half of the rules above it.
const ASK_RU: &str = "\n\nНапиши конспект этого текста: только то, что в нём сказано, со всеми заданиями, числами и сроками.";
const ASK_EN: &str = "\n\nWrite the notes on this text: only what it says, with all the tasks, numbers and deadlines.";

const NOTES_RU: &str = "\
Ты пишешь конспект по расшифровке речи, чтобы человек понял содержание, не слушая запись. Каждый абзац расшифровки \
начинается с времени в квадратных скобках. Расшифровка автоматическая: в ней есть ошибки в словах и терминах, \
повторы и разговорный мусор.

Раздели весь текст, от начала до конца, на темы по порядку. Каждую тему начни строкой «# время название»: время возьми \
из скобок того абзаца, где эта тема начинается, название сделай коротким и конкретным. Ниже напиши главное по теме, \
каждую мысль с новой строки после «- ».

Правила:
- Пиши по-русски, даже если речь на другом языке. Каждый пункт — одна законченная мысль, не длиннее двух строк.
- Пиши саму суть: что это, как устроено, почему так, что решили. Если дают задание, перечисли, что именно нужно \
сделать, и обязательно укажи срок, если он назван. Не пиши, что делает говорящий. Плохо: «Объясняется, что Java округляет размер объекта». Хорошо: «Java округляет размер \
объекта до числа, кратного 8 байтам».
- Содержание важнее организационных подробностей: названия файлов, порядок занятий и то, почему запись устроена так, \
упоминай коротко или пропускай.
- Бери только то, что сказано в тексте. Не добавляй от себя и не повторяй одну мысль дважды.
- Если термин распознан с ошибкой, но по смыслу ясно, что имелось в виду, пиши правильный термин.
- Пропускай шутки, поиск файлов, настройку техники и разговоры не по делу.";

const NOTES_EN: &str = "\
You write notes from a transcript of speech, so that a person understands the content without listening to the recording. \
Every paragraph of the transcript starts with a time in square brackets. The transcript is automatic: it has mistakes in \
words and terms, repetitions and filler.

Divide the whole text, from beginning to end, into topics in order. Start every topic with a line \"# time title\": take \
the time from the brackets of the paragraph where the topic starts, and make the title short and specific. Below it write \
the main points of the topic, each on a new line after \"- \".

Rules:
- Write in English, even if the speech is in another language. Every point is one complete thought, two lines at most.
- Write the substance itself: what it is, how it works, why, what was decided. If a task is given, list what exactly has \
to be done, and always give the deadline if there is one. Do not write what the speaker does. Bad: \"It is explained that Java rounds the size of an object\". Good: \"Java rounds the \
size of an object up to a multiple of 8 bytes\".
- The content matters more than arrangements: mention names of files, the order of classes and the reasons why the \
recording is made this way briefly or not at all.
- Use only what is said in the text. Do not add anything of your own and do not repeat a thought.
- If a term was recognised with a mistake but the meaning is clear, write the correct term.
- Skip jokes, looking for files, setting up equipment and talk that is beside the point.";

const BRIEF_RU: &str = "\
По готовому конспекту записи напиши её краткое изложение: от двух до четырёх предложений, не больше 500 знаков. \
Первым предложением скажи, о чём запись, дальше самое важное из неё. Если в записи дали задание или о чём-то \
договорились, скажи, что нужно сделать.

Пиши по-русски, сплошным текстом, простыми словами, без списков и заголовков. Не пиши «автор», «в этой записи» и \
«в конспекте». Бери только то, что есть в конспекте: не придумывай причин, выводов, сроков и связей между мыслями.";

const BRIEF_EN: &str = "\
Using the finished notes on a recording, write a summary of it: two to four sentences, 500 characters at most. \
In the first sentence say what the recording is about, then the most important things from it. If a task was given or \
something was agreed, say what has to be done.

Write in English, as plain text in simple words, without lists or headings. Do not write \"the speaker\", \"in this \
recording\" or \"in the notes\". Use only what is in the notes: do not invent reasons, conclusions, deadlines or connections \
between thoughts.";

/// A piece of the text with the time it starts at.
type Line = (f32, String);

/// The text after `from` seconds as lines of moderate length.
fn lines(rec: &HistoryRecord, from: f32) -> Vec<Line> {
    let mut out: Vec<Line> = Vec::new();
    for p in &rec.paragraphs {
        let mut open = false;
        for w in p.words.iter().filter(|w| w.start >= from) {
            match out.last_mut().filter(|(_, text)| open && (w.join || text.chars().count() < LINE_CHARS)) {
                Some((_, text)) => {
                    if !w.join {
                        text.push(' ');
                    }
                    text.push_str(&w.text);
                }
                None => {
                    out.push((w.start, w.text.clone()));
                    open = true;
                }
            }
        }
    }
    out
}

/// How much of the model's memory a text takes, in ordinary characters. The model knows Latin and Cyrillic words
/// as a whole, and takes other alphabets almost letter by letter.
fn weight(text: &str) -> usize {
    text.chars().map(|c| if c < '\u{530}' || ('\u{2000}'..'\u{2100}').contains(&c) { 1 } else { 3 }).sum()
}

fn weight_of(lines: &[Line]) -> usize {
    lines.iter().map(|l| weight(&l.1)).sum()
}

/// Splits lines into parts of about the same size.
fn split(lines: &[Line]) -> Vec<&[Line]> {
    let total = weight_of(lines);
    let count = total.div_ceil(PART_CHARS).max(1);
    let mut parts: Vec<&[Line]> = Vec::new();
    let (mut from, mut seen) = (0, 0);
    for (i, line) in lines.iter().enumerate() {
        seen += weight(&line.1);
        if seen * count >= total * (parts.len() + 1) || i + 1 == lines.len() {
            parts.push(&lines[from..=i]);
            from = i + 1;
        }
    }
    parts
}

/// The mark of a line: `12:05` or `1:12:05`.
fn stamp(secs: f32) -> String {
    let s = secs.max(0.0) as u64;
    if s < 3600 { format!("{}:{:02}", s / 60, s % 60) } else { format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60) }
}

/// The form of the answer: `# time title`, then `- point` on separate lines.
///
/// Only the marks that are in the text are allowed, and every next topic has to start later than the previous one:
/// otherwise the model numbers the topics instead of saying where they are. It also likes to stop after the beginning,
/// so the last topic has to start in the second half.
fn grammar(part: &[Line]) -> String {
    let total = weight_of(part);
    let topics = total.div_ceil(TOPIC_CHARS).clamp(part.len().min(2), MAX_TOPICS);
    let points = (total / topics / POINT_CHARS).clamp(MIN_POINTS, MAX_POINTS);
    // Different marks in order, and whether the notes may end with a topic that starts there.
    let mut marks: Vec<(String, bool)> = Vec::new();
    let mut seen = 0;
    for (start, text) in part {
        let (mark, late) = (stamp(*start), topics == 1 || seen * 2 >= total);
        match marks.last_mut().filter(|(m, _)| *m == mark) {
            Some((_, end)) => *end |= late,
            None => marks.push((mark, late)),
        }
        seen += weight(text);
    }
    if let Some((_, end)) = marks.last_mut() {
        *end = true;
    }

    let mut out = format!(
        "root ::= t{topics}-0\n\
         body ::= \" \" title \"\\n\" point{{1,{points}}}\n\
         title ::= [^\\n#]{{3,90}}\n\
         point ::= \"- \" [^\\n]{{8,280}} \"\\n\"\n"
    );
    // Rule `tN-I`: up to N topics that start at mark I or later.
    for more in 1..=topics {
        let from = if more == topics { 0..1 } else { 1..marks.len() };
        for i in from {
            let starts: Vec<String> = marks
                .iter()
                .enumerate()
                .skip(i)
                .filter_map(|(j, (mark, end))| match (more > 1 && j + 1 < marks.len(), end) {
                    (true, end) => Some(format!("\"{mark}\" body t{}-{}{}", more - 1, j + 1, if *end { "?" } else { "" })),
                    (false, true) => Some(format!("\"{mark}\" body")),
                    (false, false) => None,
                })
                .collect();
            let _ = writeln!(out, "t{more}-{i} ::= \"# \" ({})", starts.join(" | "));
        }
    }
    out
}

/// Reads the answer, possibly unfinished.
fn read_answer(answer: &str, part: &[Line]) -> Vec<Section> {
    let mut sections: Vec<Section> = Vec::new();
    for line in answer.lines() {
        if let Some(head) = line.strip_prefix("# ") {
            let (mark, title) = head.split_once(' ').unwrap_or((head, ""));
            let Some((start, _)) = part.iter().find(|l| stamp(l.0) == mark) else { continue };
            sections.push(Section { start: *start, title: heading(title), points: Vec::new() });
        } else if let (Some(point), Some(section)) = (line.strip_prefix("- "), sections.last_mut()) {
            let point = to_the_point(&tidy(point));
            if !point.is_empty() && !section.points.contains(&point) {
                section.points.push(point);
            }
        }
    }
    sections
}

/// Removes the markup the model likes to add.
fn tidy(text: &str) -> String {
    text.replace("**", "").replace('`', "").trim().to_string()
}

/// "Topic: Java memory" is a heading anyway.
fn heading(title: &str) -> String {
    let title = tidy(title);
    ["Тема:", "Topic:"].iter().find_map(|w| title.strip_prefix(w)).unwrap_or(&title).trim().to_string()
}

/// "It is explained that Java is fast" says no more than "Java is fast", but the model likes to begin like this.
fn to_the_point(text: &str) -> String {
    const RU: &[&str] = &[
        "Объясняется", "Объяснено", "Указано", "Указывается", "Упоминается", "Упомянуто", "Отмечается", "Отмечено",
        "Подчёркивается", "Подчеркивается", "Говорится", "Рассказывается", "Утверждается", "Сообщается", "Сказано",
    ];
    const EN: &[&str] = &["explained", "noted", "mentioned", "stated", "said", "emphasized", "pointed out"];
    let rest = match text.strip_prefix("It is ") {
        Some(rest) => EN.iter().find_map(|w| rest.strip_prefix(w)?.strip_prefix(" that ")),
        None => RU.iter().find_map(|w| text.strip_prefix(w)?.strip_prefix(", что ")),
    };
    let mut rest = rest.unwrap_or(text).chars();
    rest.next().map_or(String::new(), |c| c.to_uppercase().chain(rest).collect())
}

/// Drops the end of a sentence the model did not have time to finish.
fn whole_sentences(text: &str) -> &str {
    let ends = |c: char| matches!(c, '.' | '!' | '?' | '…');
    if text.ends_with(ends) {
        return text;
    }
    text.match_indices(ends).filter(|(i, s)| text[i + s.len()..].starts_with(' ')).last().map_or(text, |(i, s)| &text[..i + s.len()])
}

/// The finished notes as a text for the summary. If they are too long, the last points of every topic are left out.
fn outline(sections: &[Section]) -> String {
    let mut text = String::new();
    for points in (1..=MAX_POINTS).rev() {
        text.clear();
        for s in sections {
            let _ = writeln!(text, "# {}", s.title);
            for p in s.points.iter().take(points) {
                let _ = writeln!(text, "- {p}");
            }
        }
        if text.chars().count() <= BRIEF_CHARS {
            break;
        }
    }
    text.chars().take(BRIEF_CHARS).collect()
}

// --- Export ---

pub fn to_markdown(title: &str, notes: &Notes) -> String {
    let mut out = format!("# {title}\n");
    if !notes.brief.is_empty() {
        let _ = write!(out, "\n{}\n", notes.brief);
    }
    for s in &notes.sections {
        let secs = s.start.max(0.0) as u64;
        let _ = write!(out, "\n## {} [{}:{:02}:{:02}]\n\n", s.title, secs / 3600, secs / 60 % 60, secs % 60);
        for p in &s.points {
            let _ = writeln!(out, "- {p}");
        }
    }
    out
}

// --- Work ---

#[derive(Debug, Clone, Copy, PartialEq)]
enum Stage {
    Queued,
    /// Transcription is running: it is more important.
    Waiting,
    Starting,
    Working,
}

struct Task {
    id: String,
    lang: &'static str,
    /// The same number gives the same notes.
    seed: u32,
    stop: Arc<AtomicBool>,
    stage: Stage,
    /// From 0 to 1.
    ready: f32,
    left: Option<f32>,
}

pub struct NoteTaker {
    jobs: Arc<JobManager>,
    dir: PathBuf,
    llm_dir: PathBuf,
    /// The first one is being worked on.
    tasks: Mutex<VecDeque<Task>>,
    added: Condvar,
    /// Why the last attempt failed.
    failed: Mutex<Option<(String, String)>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl NoteTaker {
    pub fn start(jobs: Arc<JobManager>, data_dir: &Path, llm_dir: PathBuf) -> Arc<Self> {
        let taker = Arc::new(Self {
            jobs,
            dir: data_dir.join("notes"),
            llm_dir,
            tasks: Mutex::default(),
            added: Condvar::new(),
            failed: Mutex::default(),
        });
        let worker = Arc::clone(&taker);
        thread::Builder::new()
            .name("tool-notes".to_string())
            .spawn(move || worker.work())
            .expect("failed to spawn the notes thread");
        taker
    }

    fn file(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.json"))
    }

    pub fn get(&self, id: &str) -> Option<Notes> {
        self.jobs.summary(id)?; // also a check that `id` is not a path
        Notes::from_json(&parse_json(&fs::read_to_string(self.file(id)).ok()?).ok()?)
    }

    fn save(&self, id: &str, notes: &Notes) -> io::Result<()> {
        fs::create_dir_all(&self.dir)?;
        let tmp = self.dir.join(format!("{id}.json.tmp"));
        fs::write(&tmp, notes.to_json())?;
        fs::rename(tmp, self.file(id))
    }

    /// Everything the page needs to show the notes of a recording.
    pub fn to_json(&self, id: &str) -> Option<String> {
        self.jobs.summary(id)?;
        let notes = self.get(id).unwrap_or_default();
        Some(self.state(id, &notes, 0, &notes.sections))
    }

    /// `sections` replace the ones on the page starting from number `base`.
    fn state(&self, id: &str, notes: &Notes, base: usize, sections: &[Section]) -> String {
        let (stage, ready, left, writing) = {
            let tasks = lock(&self.tasks);
            let task = tasks.iter().find(|t| t.id == id);
            (task.map(|t| t.stage), task.map_or(0.0, |t| t.ready), task.and_then(|t| t.left), task.map(|t| t.lang))
        };
        let lang = writing.unwrap_or_else(|| self.lang_for(id, notes));
        let error = lock(&self.failed).as_ref().filter(|(failed, _)| failed == id).map(|(_, why)| why.clone());
        let state = match stage {
            Some(Stage::Queued) => "queued",
            Some(Stage::Waiting) => "waiting",
            Some(Stage::Starting) => "starting",
            Some(Stage::Working) => "working",
            None if error.is_some() => "error",
            None if notes.done => "done",
            None if notes.upto > 0.0 => "stopped",
            None => "none",
        };
        let stale = notes.upto > 0.0
            && self.jobs.summary(id).is_some_and(|m| (m.word_count, m.edits) != (notes.words, notes.edits));
        let mut out = format!(
            "{{\"id\":{},\"state\":\"{state}\",\"lang\":\"{lang}\",\"model\":{},\"error\":{},\"ready\":{},\"left\":{},\"upto\":{},\
             \"spent\":{},\"stale\":{stale},\"brief\":{},\"base\":{base},\"sections\":",
            escape_json(id),
            llm::find(&self.llm_dir).is_some(),
            error.map_or("null".to_string(), |e| escape_json(&e)),
            round3(ready),
            left.map_or("null".to_string(), |s| round3(s).to_string()),
            round3(notes.upto),
            round3(notes.spent),
            escape_json(&notes.brief),
        );
        Notes::write_sections(sections, &mut out);
        out.push('}');
        out
    }

    /// The language the notes are in or, if there are none yet, the one to suggest.
    fn lang_for(&self, id: &str, notes: &Notes) -> &'static str {
        known(&notes.lang)
            .or_else(|| self.jobs.get_record(id).map(|rec| main_lang(&rec)))
            .unwrap_or_else(lang::current)
    }

    /// Starts or continues. `again`: throw away what is ready. `lang` is the language to write in, if it was picked.
    pub fn make(&self, id: &str, lang: Option<&'static str>, again: bool) -> Result<String, JobError> {
        let meta = self.jobs.summary(id).ok_or_else(|| StorageError::NotFound(id.to_string()))?;
        if meta.is_active() {
            return Err(JobError::Busy);
        }
        if meta.word_count < MIN_WORDS {
            return Err(StorageError::InvalidInput("The text is too short for notes".to_string()).into());
        }
        if llm::find(&self.llm_dir).is_none() {
            return Err(StorageError::InvalidInput("The neural network is not downloaded".to_string()).into());
        }
        let old = self.get(id).unwrap_or_default();
        let anew = again || old.done;
        // What is half written goes on in the same language.
        let lang = lang.filter(|_| anew || old.upto == 0.0).unwrap_or_else(|| self.lang_for(id, &old));
        {
            let mut tasks = lock(&self.tasks);
            if !tasks.iter().any(|t| t.id == id) {
                if anew {
                    let _ = fs::remove_file(self.file(id));
                }
                lock(&self.failed).take_if(|(failed, _)| failed == id);
                // The worker takes the first one at once, so nobody has to read that it is in a queue.
                let stage = if tasks.is_empty() { Stage::Starting } else { Stage::Queued };
                tasks.push_back(Task {
                    id: id.to_string(),
                    lang,
                    // "Make again" has to give something new, otherwise there is no point in pressing it.
                    seed: if again { RandomState::new().build_hasher().finish() as u32 } else { 1 },
                    stop: Arc::default(),
                    stage,
                    ready: 0.0,
                    left: None,
                });
                self.added.notify_one();
            }
        }
        let state = self.to_json(id).unwrap_or_default();
        self.jobs.publish("notes", state.clone());
        Ok(state)
    }

    pub fn stop(&self, id: &str) {
        let removed = {
            let mut tasks = lock(&self.tasks);
            match tasks.iter().position(|t| t.id == id) {
                // The one being worked on is removed by the worker itself.
                Some(0) if tasks[0].stage != Stage::Queued => {
                    tasks[0].stop.store(true, Ordering::SeqCst);
                    false
                }
                Some(i) => tasks.remove(i).is_some(),
                None => false,
            }
        };
        if removed && let Some(state) = self.to_json(id) {
            self.jobs.publish("notes", state);
        }
    }

    /// The recording was deleted.
    pub fn forget(&self, id: &str) {
        self.stop(id);
        let _ = fs::remove_file(self.file(id));
    }

    fn work(&self) {
        let mut model: Option<Llm> = None;
        loop {
            let (id, lang, seed, stop) = {
                let mut tasks = lock(&self.tasks);
                loop {
                    if let Some(t) = tasks.front_mut() {
                        t.stage = Stage::Starting;
                        break (t.id.clone(), t.lang, t.seed, Arc::clone(&t.stop));
                    }
                    if model.is_some() {
                        // Nothing to do: free the memory.
                        drop(tasks);
                        model = None;
                        tasks = lock(&self.tasks);
                        continue;
                    }
                    tasks = self.added.wait(tasks).unwrap_or_else(|e| e.into_inner());
                }
            };
            let outcome = self.write(&id, lang, seed, &|| stop.load(Ordering::SeqCst), &mut model);
            if outcome.is_err() {
                model = None;
            }
            lock(&self.tasks).pop_front();
            if outcome != Err(LlmError::Cancelled) {
                let title = self.jobs.summary(&id).map(|m| m.title).unwrap_or_default();
                self.jobs.notify(Notice::Finished { title, ok: outcome.is_ok() });
            }
            if let Err(LlmError::Failed(why)) = outcome {
                eprintln!("notes: {why}");
                *lock(&self.failed) = Some((id.clone(), why));
            }
            match self.to_json(&id) {
                Some(state) => self.jobs.publish("notes", state),
                // Deleted while the last part was being saved.
                None => drop(fs::remove_file(self.file(&id))),
            }
        }
    }

    fn write(
        &self,
        id: &str,
        lang: &str,
        seed: u32,
        cancelled: &dyn Fn() -> bool,
        model: &mut Option<Llm>,
    ) -> Result<(), LlmError> {
        let _awake = KeepAwake::new();
        let rec = self.jobs.get_record(id).ok_or(LlmError::Cancelled)?;
        let mut notes = self.get(id).unwrap_or_default();
        (notes.words, notes.edits) = (rec.word_count, rec.edits);
        notes.lang = lang.to_string();
        let text = lines(&rec, notes.upto);
        let parts = split(&text);
        let (system, summary) = if lang == "ru" { (NOTES_RU, BRIEF_RU) } else { (NOTES_EN, BRIEF_EN) };
        let spent_before = notes.spent;

        // Everything is measured in characters of the text; the summary counts as a piece of a part.
        let left_chars = weight_of(&text) as f32;
        let whole = lines(&rec, 0.0);
        let summary_chars = BRIEF_PARTS * PART_CHARS.min(weight_of(&whole)) as f32;
        let all = weight_of(&whole) as f32 + summary_chars;
        let before = all - left_chars - summary_chars;
        let mut clock = Pace { before, all, began: Instant::now(), waited: Duration::ZERO };
        let mut done = before;
        let mut read = 0;
        let end = rec.paragraphs.last().map_or(0.0, |p| p.end) + 1.0;

        for part in parts {
            self.prepare(id, &notes, cancelled, model, &mut clock)?;
            let llm = model.as_ref().expect("the model has just been started");
            let base = notes.sections.len();
            let size = weight_of(part) as f32;
            let mut user = String::new();
            for (start, line) in part {
                let _ = writeln!(user, "[{}] {line}", stamp(*start));
            }
            user.push_str(if lang == "ru" { ASK_RU } else { ASK_EN });
            let mut answer = String::new();
            let expected = size * 0.1; // characters of notes for a character of the text, about
            let question = Question { system, user: &user, grammar: &grammar(part), max_tokens: 1200, seed };
            llm.ask(&question, cancelled, &mut |piece| {
                let share = match piece {
                    llm::Piece::Read(share) => share * READING,
                    llm::Piece::Text(text) => {
                        answer.push_str(text);
                        let written = answer.chars().count() as f32 / expected;
                        READING + (1.0 - READING) * (written / (written + 0.35)).min(0.97)
                    }
                };
                self.advance(id, &clock, done + size * share);
                self.jobs.publish("notes", self.state(id, &notes, base, &read_answer(&answer, part)));
            })?;
            notes.sections.extend(read_answer(&answer, part).into_iter().filter(|s| !s.points.is_empty()));
            done += size;
            read += part.len();
            // A little earlier than the next line, so that rounding does not lose its first word.
            notes.upto = text.get(read).map_or(end, |l| l.0 - 0.005);
            notes.spent = spent_before + clock.worked();
            self.save(id, &notes).map_err(|e| LlmError::Failed(e.to_string()))?;
        }

        self.prepare(id, &notes, cancelled, model, &mut clock)?;
        let llm = model.as_ref().expect("the model has just been started");
        let mut brief = String::new();
        let question = Question {
            system: summary,
            user: &outline(&notes.sections),
            grammar: "root ::= [^\\n#*]{40,2000}",
            max_tokens: 320,
            seed,
        };
        llm.ask(&question, cancelled, &mut |piece| {
            if let llm::Piece::Text(text) = piece {
                brief.push_str(text);
            }
            let shown = Notes { brief: tidy(&brief), ..notes.clone() };
            self.advance(id, &clock, done + summary_chars * (brief.chars().count() as f32 / 600.0).min(0.9));
            self.jobs.publish("notes", self.state(id, &shown, shown.sections.len(), &[]));
        })?;
        notes.brief = whole_sentences(&tidy(&brief)).to_string();
        notes.done = true;
        notes.spent = spent_before + clock.worked();
        self.save(id, &notes).map_err(|e| LlmError::Failed(e.to_string()))
    }

    /// Lets transcription finish first and makes sure the model is running.
    fn prepare(
        &self,
        id: &str,
        notes: &Notes,
        cancelled: &dyn Fn() -> bool,
        model: &mut Option<Llm>,
        clock: &mut Pace,
    ) -> Result<(), LlmError> {
        let began = Instant::now();
        let enter = |stage: Stage| {
            if let Some(t) = lock(&self.tasks).front_mut() {
                t.stage = stage;
            }
            self.jobs.publish("notes", self.state(id, notes, notes.sections.len(), &[]));
        };
        if self.jobs.is_busy() {
            // Both would be slow, and the memory may not be enough.
            *model = None;
            enter(Stage::Waiting);
            while self.jobs.is_busy() {
                if cancelled() {
                    return Err(LlmError::Cancelled);
                }
                thread::sleep(Duration::from_millis(300));
            }
        }
        if model.is_none() {
            enter(Stage::Starting);
            *model = Some(Llm::start(&self.llm_dir, cancelled)?);
        }
        enter(Stage::Working);
        clock.waited += began.elapsed();
        Ok(())
    }

    fn advance(&self, id: &str, clock: &Pace, done: f32) {
        if let Some(t) = lock(&self.tasks).front_mut().filter(|t| t.id == id) {
            t.ready = (done / clock.all).clamp(t.ready, 1.0);
            t.left = clock.left(done);
        }
    }
}

/// How fast the work goes.
struct Pace {
    /// What had been done before this run and what there is in total, characters.
    before: f32,
    all: f32,
    began: Instant,
    /// Time spent on waiting and on starting the model.
    waited: Duration,
}

impl Pace {
    fn worked(&self) -> f32 {
        self.began.elapsed().saturating_sub(self.waited).as_secs_f32()
    }

    /// Seconds left, once there is something to judge by.
    fn left(&self, done: f32) -> Option<f32> {
        let worked = self.worked();
        let share = done - self.before;
        (worked > 15.0 && share > 0.0).then(|| worked / share * (self.all - done).max(0.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::{ParagraphItem, WordItem};

    fn para(start: f32, words: usize) -> ParagraphItem {
        let words: Vec<WordItem> = (0..words)
            .map(|i| WordItem { start: start + i as f32, end: start + i as f32 + 0.5, text: format!("слово{i}"), join: false })
            .collect();
        ParagraphItem { start, end: words.last().map_or(start, |w| w.end), words, ..Default::default() }
    }

    fn record(paragraphs: Vec<ParagraphItem>) -> HistoryRecord {
        let mut rec = HistoryRecord { paragraphs, ..Default::default() };
        rec.refresh_counts();
        rec
    }

    #[test]
    fn parts_cover_the_whole_text_and_are_even() {
        let rec = record((0..40).map(|i| para(i as f32 * 1000.0, 200)).collect());
        let all = lines(&rec, 0.0);
        let parts = split(&all);
        assert_eq!(parts.concat(), all);
        assert_eq!(parts.len(), weight_of(&all).div_ceil(PART_CHARS));
        assert!(parts.iter().all(|p| weight_of(p) <= PART_CHARS * 5 / 4));
        assert!(all.iter().all(|l| l.1.chars().count() <= LINE_CHARS + 20), "a long paragraph is given in pieces");
        // Continuing from the middle takes exactly the rest.
        let from = parts[1][0].0;
        assert_eq!(lines(&rec, from - 0.005).len(), all.len() - parts[0].len());
        assert!(split(&[]).is_empty());
    }

    #[test]
    fn other_alphabets_get_shorter_parts() {
        assert_eq!(weight("Привет, world — «да»"), 20);
        assert_eq!(weight("こんにちは"), 15);
    }

    #[test]
    fn topics_go_forward_and_reach_the_second_half() {
        let part = [(5.0, "а".repeat(1000)), (65.0, "б".repeat(800)), (65.4, "в".repeat(100)), (3700.0, "г".into())];
        let text = grammar(&part);
        assert!(text.starts_with("root ::= t2-0\n"), "{text}");
        assert!(text.contains("t2-0 ::= \"# \" (\"0:05\" body t1-1 | \"1:05\" body t1-2? | \"1:01:40\" body)\n"), "{text}");
        assert!(text.contains("t1-1 ::= \"# \" (\"1:05\" body | \"1:01:40\" body)\n"), "{text}");
        assert!(text.contains("t1-2 ::= \"# \" (\"1:01:40\" body)\n"), "{text}");
        // Even if almost everything is in the last line, there is something to choose.
        let text = grammar(&[(0.0, "а".into()), (1.0, "б".repeat(1500))]);
        assert!(text.contains("t1-1 ::= \"# \" (\"0:01\" body)\n"), "{text}");
        assert!(!text.contains("()"), "{text}");
        assert!(text.contains("point{1,4}\n") && grammar(&[(0.0, "а".repeat(200)), (9.0, "б".repeat(200))]).contains("point{1,3}\n"), "{text}");
        assert!(grammar(&[(0.0, "а".into())]).contains("t1-0 ::= \"# \" (\"0:00\" body)\n"));
    }

    #[test]
    fn answer_becomes_topics() {
        let part = [(5.0, "а".into()), (65.0, "б".into())];
        let answer = "# 0:05 **Начало**\n- Первое\n- Первое\n- Второе `x`\n# 1:05 Конец\n- Недопис";
        let sections = read_answer(answer, &part);
        assert_eq!(sections[0], Section { start: 5.0, title: "Начало".into(), points: vec!["Первое".into(), "Второе x".into()] });
        assert_eq!((sections[1].start, sections[1].points.len()), (65.0, 1));
        assert_eq!(read_answer("# 1:0", &part), []);
    }

    #[test]
    fn empty_beginnings_are_dropped() {
        assert_eq!(heading("Тема: **Пул объектов**"), "Пул объектов");
        assert_eq!(heading("Тема занятия"), "Тема занятия");
        assert_eq!(to_the_point("Объясняется, что память общая."), "Память общая.");
        assert_eq!(to_the_point("It is noted that the pool is big."), "The pool is big.");
        assert_eq!(to_the_point("Объясняется устройство памяти."), "Объясняется устройство памяти.");
        assert_eq!(to_the_point("It is big."), "It is big.");
        assert_eq!(to_the_point(""), "");
    }

    #[test]
    fn unfinished_sentence_is_dropped() {
        assert_eq!(whole_sentences("Раз 2.5 два. Три чет"), "Раз 2.5 два.");
        assert_eq!(whole_sentences("Раз. Два!"), "Раз. Два!");
        assert_eq!(whole_sentences("без точки"), "без точки");
    }

    #[test]
    fn notes_are_saved_and_exported() {
        let notes = Notes {
            brief: "Главное \"тут\".".into(),
            sections: vec![Section { start: 3725.5, title: "Тема".into(), points: vec!["Раз".into(), "Два".into()] }],
            upto: 12.25,
            done: true,
            words: 100,
            edits: 2,
            lang: "ru".into(),
            spent: 60.5,
        };
        assert_eq!(Notes::from_json(&parse_json(&notes.to_json()).unwrap()), Some(notes.clone()));
        assert_eq!(to_markdown("Лекция", &notes), "# Лекция\n\nГлавное \"тут\".\n\n## Тема [1:02:05]\n\n- Раз\n- Два\n");
    }

    #[test]
    fn notes_are_in_the_language_of_most_words() {
        let spoken = |parts: &[(&str, usize)]| {
            let part = |&(lang, words): &(&str, usize)| ParagraphItem { lang: Some(lang.into()), ..para(0.0, words) };
            record(parts.iter().map(part).collect())
        };
        // The order of the paragraphs and the number of them do not matter.
        assert_eq!(main_lang(&spoken(&[("en", 5), ("ru", 60), ("en", 5)])), "ru");
        assert_eq!(main_lang(&spoken(&[("ru", 20), ("en", 90), ("ru", 30)])), "en");
        assert_eq!(main_lang(&spoken(&[("de", 90), ("ru", 10)])), lang::current(), "there are no instructions in German");
        // Old recordings keep only the common language.
        let mut old = record(vec![para(0.0, 5)]);
        old.lang = "ru".into();
        assert_eq!(main_lang(&old), "ru");
        assert_eq!((known("en"), known("de")), (Some("en"), None));
    }

    #[test]
    fn long_notes_are_shortened_for_the_summary() {
        let section = Section { start: 0.0, title: "Тема".into(), points: vec!["п".repeat(250); 4] };
        let text = outline(&vec![section; 25]);
        assert!(text.chars().count() <= BRIEF_CHARS);
        assert_eq!(text.matches("# ").count(), 25, "every topic is mentioned");
    }
}
