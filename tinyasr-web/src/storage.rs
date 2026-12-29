use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::config::normalize_path;
use crate::json::{JsonValue, parse_json, write_escaped_string};

static ID_COUNTER: AtomicU64 = AtomicU64::new(1);

/// This much of the beginning of a file is enough to read everything except the text.
const HEADER_BYTES: u64 = 64 * 1024;
const PREVIEW_CHARS: usize = 160;

#[derive(Debug, Clone, PartialEq)]
pub struct WordItem {
    pub text: String,
    pub start: f32,
    pub end: f32,
    pub join: bool,
}

impl WordItem {
    fn write_json(&self, out: &mut String) {
        out.push_str("{\"text\":");
        write_escaped_string(&self.text, out);
        let _ = write!(
            out,
            ",\"start\":{},\"end\":{},\"join\":{}}}",
            round3(self.start),
            round3(self.end),
            self.join
        );
    }

    pub fn to_json_value(&self) -> JsonValue {
        JsonValue::Object(vec![
            ("text".to_string(), JsonValue::String(self.text.clone())),
            ("start".to_string(), JsonValue::Number(round3(self.start))),
            ("end".to_string(), JsonValue::Number(round3(self.end))),
            ("join".to_string(), JsonValue::Bool(self.join)),
        ])
    }

    pub fn from_json_value(val: &JsonValue) -> Result<Self, String> {
        let num = |k: &str| {
            val.get(k)
                .and_then(JsonValue::as_f32)
                .ok_or_else(|| format!("word missing '{k}'"))
        };
        Ok(Self {
            text: val
                .get("text")
                .and_then(JsonValue::as_str)
                .ok_or_else(|| "word missing 'text'".to_string())?
                .to_string(),
            start: num("start")?,
            end: num("end")?,
            join: val.get("join").and_then(JsonValue::as_bool).unwrap_or(false),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct ParagraphItem {
    pub start: f32,
    pub end: f32,
    pub lang: Option<String>,
    pub words: Vec<WordItem>,
}

impl ParagraphItem {
    pub fn text(&self) -> String {
        crate::export::join_words(&self.words)
    }

    fn write_json(&self, out: &mut String) {
        let _ = write!(out, "{{\"start\":{},\"end\":{}", round3(self.start), round3(self.end));
        if let Some(lang) = self.lang.as_deref().filter(|l| !l.is_empty()) {
            out.push_str(",\"lang\":");
            write_escaped_string(lang, out);
        }
        out.push_str(",\"words\":[");
        for (i, w) in self.words.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            w.write_json(out);
        }
        out.push_str("]}");
    }

    /// Compact form for the interface: words, their times in milliseconds from the start of the paragraph and the
    /// indexes of words written without a space before them. Three times smaller, which matters for long recordings.
    pub fn write_compact(&self, out: &mut String) {
        let ms = |t: f32| ((t - self.start) as f64 * 1000.0).round().max(0.0) as i64;
        let _ = write!(out, "{{\"s\":{},\"e\":{},\"l\":", round3(self.start), round3(self.end));
        write_escaped_string(self.lang.as_deref().unwrap_or(""), out);
        out.push_str(",\"w\":[");
        for (i, w) in self.words.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            write_escaped_string(&w.text, out);
        }
        out.push_str("],\"t\":[");
        for (i, w) in self.words.iter().enumerate() {
            let _ = write!(out, "{}{},{}", if i > 0 { "," } else { "" }, ms(w.start), ms(w.end));
        }
        out.push_str("],\"j\":[");
        let mut first = true;
        for (i, _) in self.words.iter().enumerate().filter(|(_, w)| w.join) {
            let _ = write!(out, "{}{i}", if first { "" } else { "," });
            first = false;
        }
        out.push_str("]}");
    }

    pub fn from_json_value(val: &JsonValue) -> Result<Self, String> {
        let num = |k: &str| {
            val.get(k)
                .and_then(JsonValue::as_f32)
                .ok_or_else(|| format!("paragraph missing '{k}'"))
        };
        Ok(Self {
            start: num("start")?,
            end: num("end")?,
            lang: val
                .get("lang")
                .and_then(JsonValue::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            words: val
                .get("words")
                .and_then(JsonValue::as_array)
                .ok_or_else(|| "paragraph missing 'words'".to_string())?
                .iter()
                .map(WordItem::from_json_value)
                .collect::<Result<_, _>>()?,
        })
    }
}

/// Everything about a recording except the text. This is what the list shows.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct HistorySummary {
    pub id: String,
    pub title: String,
    pub created_at: String,
    pub source_path: String,
    pub source_kind: String,
    pub media_type: String,
    pub lang: String,
    pub lang_mode: String,
    pub lang_prob: Option<f32>,
    pub duration_secs: Option<f32>,
    pub processed_secs: f32,
    pub processing_secs: f32,
    pub speed_x: Option<f32>,
    pub status: String,
    pub error: Option<String>,
    /// How many times work was continued automatically after closing the program without reaching the end.
    pub auto_resumes: u32,
    /// How many times the text was corrected by hand.
    pub edits: usize,
    pub preview: String,
    pub word_count: usize,
    pub para_count: usize,
}

impl HistorySummary {
    pub fn source_exists(&self) -> bool {
        !self.source_path.is_empty() && Path::new(&self.source_path).is_file()
    }

    pub fn is_active(&self) -> bool {
        matches!(self.status.as_str(), "queued" | "processing" | "recording")
    }

    /// Fields without the braces. `source_exists` depends on the disk, so it is not written to the file.
    fn write_fields(&self, out: &mut String, for_api: bool) {
        let mut text = |key: &str, val: &str| {
            if !out.ends_with('{') {
                out.push(',');
            }
            let _ = write!(out, "\"{key}\":");
            write_escaped_string(val, out);
        };
        text("id", &self.id);
        text("title", &self.title);
        text("created_at", &self.created_at);
        text("source_path", &self.source_path);
        text("source_kind", &self.source_kind);
        text("media_type", &self.media_type);
        text("lang", &self.lang);
        text("lang_mode", &self.lang_mode);
        text("status", &self.status);
        text("preview", &self.preview);
        out.push_str(",\"error\":");
        match &self.error {
            Some(e) => write_escaped_string(e, out),
            None => out.push_str("null"),
        }
        if for_api {
            let _ = write!(out, ",\"source_exists\":{}", self.source_exists());
        }
        let opt = |v: Option<f32>| v.filter(|n| n.is_finite()).map_or("null".to_string(), |n| round3(n).to_string());
        let _ = write!(
            out,
            ",\"lang_prob\":{},\"duration_secs\":{dur},\"total_secs\":{dur},\"processed_secs\":{},\
             \"processing_secs\":{},\"speed_x\":{},\"auto_resumes\":{},\"edits\":{},\"word_count\":{},\"para_count\":{}",
            opt(self.lang_prob),
            round3(self.processed_secs),
            round3(self.processing_secs),
            opt(self.speed_x),
            self.auto_resumes,
            self.edits,
            self.word_count,
            self.para_count,
            dur = opt(self.duration_secs),
        );
    }

    pub fn to_json(&self) -> String {
        let mut out = String::with_capacity(1024);
        out.push('{');
        self.write_fields(&mut out, true);
        out.push('}');
        out
    }

    fn from_json_value(val: &JsonValue) -> Result<Self, String> {
        let text = |k: &str| val.get(k).and_then(JsonValue::as_str).map(str::to_string);
        let need = |k: &str| text(k).ok_or_else(|| format!("record missing '{k}'"));
        let num = |k: &str| val.get(k).and_then(JsonValue::as_f32);
        let count = |k: &str| val.get(k).and_then(JsonValue::as_u64).unwrap_or(0) as usize;
        Ok(Self {
            id: need("id")?,
            title: need("title")?,
            created_at: need("created_at")?,
            source_path: need("source_path")?,
            source_kind: text("source_kind").unwrap_or_else(|| "local".to_string()),
            media_type: text("media_type").unwrap_or_else(|| "audio".to_string()),
            lang: text("lang").unwrap_or_default(),
            lang_mode: text("lang_mode").unwrap_or_else(|| "auto".to_string()),
            lang_prob: num("lang_prob"),
            duration_secs: num("duration_secs").or_else(|| num("total_secs")),
            processed_secs: num("processed_secs").unwrap_or(0.0),
            processing_secs: num("processing_secs").unwrap_or(0.0),
            speed_x: num("speed_x"),
            status: text("status").unwrap_or_else(|| "done".to_string()),
            error: text("error"),
            auto_resumes: count("auto_resumes") as u32,
            edits: count("edits"),
            preview: text("preview").unwrap_or_default(),
            word_count: count("word_count"),
            para_count: count("para_count"),
        })
    }
}

/// A whole recording, with the text.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct HistoryRecord {
    pub meta: HistorySummary,
    /// Waveform for the seek bar, 0–255.
    pub peaks: Vec<u8>,
    pub paragraphs: Vec<ParagraphItem>,
}

impl std::ops::Deref for HistoryRecord {
    type Target = HistorySummary;
    fn deref(&self) -> &HistorySummary {
        &self.meta
    }
}

impl std::ops::DerefMut for HistoryRecord {
    fn deref_mut(&mut self) -> &mut HistorySummary {
        &mut self.meta
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Form {
    Disk,
    Api,
    Compact,
}

impl HistoryRecord {
    pub fn to_disk_json(&self) -> String {
        self.write(Form::Disk)
    }

    pub fn to_api_json(&self) -> String {
        self.write(Form::Api)
    }

    pub fn to_compact_json(&self) -> String {
        self.write(Form::Compact)
    }

    /// The text is always the last field: the list reads only the beginning of the file.
    fn write(&self, form: Form) -> String {
        let mut out = String::with_capacity(2048 + self.word_count * 64);
        out.push('{');
        self.meta.write_fields(&mut out, form != Form::Disk);
        out.push_str(",\"peaks\":\"");
        out.push_str(&to_hex(&self.peaks));
        out.push_str("\",\"paragraphs\":[");
        for (i, p) in self.paragraphs.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            if form == Form::Compact {
                p.write_compact(&mut out);
            } else {
                p.write_json(&mut out);
            }
        }
        out.push_str("]}");
        out
    }

    pub fn from_json_value(val: &JsonValue) -> Result<Self, String> {
        let mut rec = Self {
            meta: HistorySummary::from_json_value(val)?,
            peaks: val.get("peaks").and_then(JsonValue::as_str).map(from_hex).unwrap_or_default(),
            paragraphs: match val.get("paragraphs").and_then(JsonValue::as_array) {
                Some(arr) => arr.iter().map(ParagraphItem::from_json_value).collect::<Result<_, _>>()?,
                None => Vec::new(),
            },
        };
        rec.refresh_counts();
        Ok(rec)
    }

    /// Recalculates what the list derives from the text.
    pub fn refresh_counts(&mut self) {
        self.meta.word_count = self.paragraphs.iter().map(|p| p.words.len()).sum();
        self.meta.para_count = self.paragraphs.len();
        self.meta.preview = build_preview(&self.paragraphs, PREVIEW_CHARS);
    }

    /// Updates the beginning of the text for the list until there is enough of it.
    pub fn refresh_preview(&mut self) {
        if !self.meta.preview.ends_with('…') {
            self.meta.preview = build_preview(&self.paragraphs, PREVIEW_CHARS);
        }
    }
}

pub fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::with_capacity(bytes.len() * 2), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

fn from_hex(text: &str) -> Vec<u8> {
    text.as_bytes()
        .chunks_exact(2)
        .map_while(|c| u8::from_str_radix(std::str::from_utf8(c).ok()?, 16).ok())
        .collect()
}

#[derive(Debug)]
pub enum StorageError {
    NotFound(String),
    SourceMissing(String),
    InvalidInput(String),
    Io(io::Error),
}

impl std::fmt::Display for StorageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StorageError::NotFound(id) => write!(f, "Recording not found: {id}"),
            StorageError::SourceMissing(p) => write!(f, "File not found: {p}"),
            StorageError::InvalidInput(msg) => write!(f, "{msg}"),
            StorageError::Io(e) => write!(f, "Disk error: {e}"),
        }
    }
}

impl std::error::Error for StorageError {}

impl From<io::Error> for StorageError {
    fn from(value: io::Error) -> Self {
        StorageError::Io(value)
    }
}

pub struct Storage {
    data_dir: PathBuf,
    history_dir: PathBuf,
    media_dir: PathBuf,
    cache_dir: PathBuf,
    /// Only the details for the list are in memory; the text is read from disk when a recording is opened.
    records: RwLock<HashMap<String, HistorySummary>>,
    /// Files are written one at a time and without holding `records`, so that the list does not wait for the disk.
    writing: Mutex<()>,
    /// Recordings interrupted by closing the program.
    interrupted: Mutex<Vec<String>>,
}

impl Storage {
    pub fn open(data_dir: impl AsRef<Path>) -> io::Result<Self> {
        let data_dir = normalize_path(data_dir.as_ref());
        let history_dir = data_dir.join("history");
        let media_dir = data_dir.join("media");
        let cache_dir = data_dir.join("cache");

        fs::create_dir_all(&history_dir)?;
        fs::create_dir_all(&media_dir)?;
        fs::create_dir_all(&cache_dir)?;

        let mut map = HashMap::new();
        let mut interrupted = Vec::new();
        for entry in fs::read_dir(&history_dir)? {
            let path = entry?.path();
            if path.extension().and_then(|s| s.to_str()) != Some("json") || !path.is_file() {
                continue;
            }
            let Some(mut meta) = read_summary(&path) else {
                continue;
            };
            if meta.is_active() {
                meta.status = "interrupted".to_string();
                if let Some(mut rec) = read_record(&path) {
                    rec.meta.status = "interrupted".to_string();
                    let _ = write_atomic(&history_dir, &rec.id, &rec.to_disk_json());
                }
                interrupted.push(meta.id.clone());
            }
            map.insert(meta.id.clone(), meta);
        }
        interrupted.sort();

        Ok(Self {
            data_dir,
            history_dir,
            media_dir,
            cache_dir,
            records: RwLock::new(map),
            writing: Mutex::new(()),
            interrupted: Mutex::new(interrupted),
        })
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub fn history_dir(&self) -> &Path {
        &self.history_dir
    }

    pub fn media_dir(&self) -> &Path {
        &self.media_dir
    }

    pub fn cache_dir(&self) -> &Path {
        &self.cache_dir
    }

    /// What was interrupted when the program was last closed; returned once.
    pub fn take_interrupted(&self) -> Vec<String> {
        std::mem::take(&mut *self.interrupted.lock().expect("storage lock poisoned"))
    }

    /// Generates a monotonic collision-free ID (`YYYYMMDDTHHMMSSZ_XXXX`) and ISO-8601 UTC timestamp.
    pub fn next_id_and_timestamp(&self) -> (String, String) {
        let now = SystemTime::now();
        let secs = now
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let (year, month, day, hour, min, sec) = utc_ymdhms(secs);
        let created_at = format!("{year:04}-{month:02}-{day:02}T{hour:02}:{min:02}:{sec:02}Z");

        loop {
            let seq = ID_COUNTER.fetch_add(1, Ordering::Relaxed) & 0xFFFF;
            let id = format!("{year:04}{month:02}{day:02}T{hour:02}{min:02}{sec:02}Z_{seq:04x}");
            let json_path = self.history_dir.join(format!("{id}.json"));
            let guard = self.records.read().expect("storage lock poisoned");
            if !guard.contains_key(&id) && !json_path.exists() {
                return (id, created_at);
            }
        }
    }

    pub fn media_dest_path(&self, id: &str, original_filename: &str) -> PathBuf {
        let safe = sanitize_filename(original_filename);
        normalize_path(&self.media_dir.join(format!("{id}_{safe}")))
    }

    pub fn insert(&self, record: &HistoryRecord) -> Result<(), StorageError> {
        let _writing = self.writing.lock().expect("storage lock poisoned");
        write_atomic(&self.history_dir, &record.id, &record.to_disk_json())?;
        self.remember(record.meta.clone());
        Ok(())
    }

    /// Saves a recording unless it was deleted in the meantime.
    pub fn update_record(&self, record: &HistoryRecord) -> Result<(), StorageError> {
        self.write(record.meta.clone(), &record.to_disk_json())
    }

    /// The same for file contents that are already prepared.
    pub fn write(&self, meta: HistorySummary, json: &str) -> Result<(), StorageError> {
        let _writing = self.writing.lock().expect("storage lock poisoned");
        if self.summary(&meta.id).is_none() {
            return Ok(());
        }
        write_atomic(&self.history_dir, &meta.id, json)?;
        self.remember(meta);
        Ok(())
    }

    fn remember(&self, meta: HistorySummary) {
        let mut guard = self.records.write().expect("storage lock poisoned");
        guard.insert(meta.id.clone(), meta);
    }

    pub fn summary(&self, id: &str) -> Option<HistorySummary> {
        self.records.read().expect("storage lock poisoned").get(id).cloned()
    }

    /// A recording with its text, read from disk.
    pub fn get(&self, id: &str) -> Option<HistoryRecord> {
        self.summary(id)?;
        read_record(&self.history_dir.join(format!("{id}.json")))
    }

    pub fn list_summaries(&self) -> Vec<HistorySummary> {
        let mut list: Vec<HistorySummary> = {
            let guard = self.records.read().expect("storage lock poisoned");
            guard.values().cloned().collect()
        };
        list.sort_by(|a, b| {
            b.created_at
                .cmp(&a.created_at)
                .then_with(|| b.id.cmp(&a.id))
        });
        list
    }

    pub fn update_meta(
        &self,
        id: &str,
        title: Option<String>,
        source_path: Option<String>,
    ) -> Result<HistoryRecord, StorageError> {
        let mut rec = self.get(id).ok_or_else(|| StorageError::NotFound(id.to_string()))?;
        apply_meta(&mut rec, title, source_path)?;
        self.update_record(&rec)?;
        Ok(rec)
    }

    pub fn delete(&self, id: &str) -> Result<(), StorageError> {
        let _writing = self.writing.lock().expect("storage lock poisoned");
        let removed = {
            let mut guard = self.records.write().expect("storage lock poisoned");
            guard
                .remove(id)
                .ok_or_else(|| StorageError::NotFound(id.to_string()))?
        };

        let _ = remove_if_exists(&self.history_dir.join(format!("{id}.json")));
        let _ = remove_if_exists(&self.history_dir.join(format!("{id}.json.tmp")));

        // Picture for the list and copy for the player
        if let Ok(entries) = fs::read_dir(&self.cache_dir) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let rest = name.to_str().and_then(|n| n.strip_prefix(id));
                if rest.is_some_and(|r| r.starts_with("_compat.") || r.starts_with("_thumb.")) {
                    let _ = remove_if_exists(&entry.path());
                }
            }
        }

        // Only our own files inside data/media/ are deleted, never the person's.
        if matches!(removed.source_kind.as_str(), "uploaded" | "mic") && !removed.source_path.is_empty() {
            let src = normalize_path(Path::new(&removed.source_path));
            if src.starts_with(&self.media_dir) {
                let _ = remove_if_exists(&src);
            }
        }

        Ok(())
    }
}

/// Checks and applies a new title and a new path to the file.
pub fn apply_meta(
    rec: &mut HistoryRecord,
    title: Option<String>,
    source_path: Option<String>,
) -> Result<(), StorageError> {
    if let Some(title) = title {
        let trimmed = title.trim();
        if trimmed.is_empty() {
            return Err(StorageError::InvalidInput("The title cannot be empty".to_string()));
        }
        rec.meta.title = trimmed.chars().take(200).collect();
    }
    if let Some(path) = source_path {
        let trimmed = path.trim();
        if trimmed.is_empty() {
            return Err(StorageError::InvalidInput("No file path given".to_string()));
        }
        let norm = normalize_path(Path::new(trimmed));
        if !norm.is_file() {
            return Err(StorageError::SourceMissing(norm.to_string_lossy().into_owned()));
        }
        rec.meta.source_path = norm.to_string_lossy().into_owned();
        // Now it is the person's own file, not our copy: it must not be deleted along with the recording.
        rec.meta.source_kind = "local".to_string();
    }
    Ok(())
}

fn read_record(path: &Path) -> Option<HistoryRecord> {
    let text = fs::read_to_string(path).ok()?;
    HistoryRecord::from_json_value(&parse_json(&text).ok()?).ok()
}

/// Details for the list from the beginning of a file. Old files that lack them are read completely.
fn read_summary(path: &Path) -> Option<HistorySummary> {
    const TEXT_FIELD: &[u8] = b",\"paragraphs\":[";
    let mut head = Vec::new();
    fs::File::open(path).ok()?.take(HEADER_BYTES).read_to_end(&mut head).ok()?;
    if let Some(at) = head.windows(TEXT_FIELD.len()).position(|w| w == TEXT_FIELD)
        && let Ok(fields) = std::str::from_utf8(&head[..at])
        && fields.contains("\"word_count\":")
        && let Ok(json) = parse_json(&format!("{fields}}}"))
    {
        return HistorySummary::from_json_value(&json).ok();
    }
    read_record(path).map(|r| r.meta)
}

fn remove_if_exists(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

fn write_atomic(history_dir: &Path, id: &str, json: &str) -> io::Result<()> {
    let tmp_path = history_dir.join(format!("{id}.json.tmp"));
    {
        let mut f = fs::File::create(&tmp_path)?;
        f.write_all(json.as_bytes())?;
        // Otherwise the new file may turn out empty after a power cut.
        f.sync_data()?;
    }
    fs::rename(&tmp_path, history_dir.join(format!("{id}.json")))
}

/// Strictly sanitizes an untrusted filename for Windows storage:
/// - Strips directory prefixes (`/` and `\`)
/// - Replaces `<>:"/\|?*` and control characters (`< 0x20`, `0x7F`) with `_`
/// - Guards Windows reserved device names (`CON`, `PRN`, `AUX`, `NUL`, `COM1..9`, `LPT1..9`)
/// - Caps length while preserving file extension
pub fn sanitize_filename(raw: &str) -> String {
    let base = raw
        .rsplit(['/', '\\'])
        .find(|seg| !seg.is_empty())
        .unwrap_or("");

    let cleaned: String = base
        .chars()
        .map(|c| {
            if matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
                || (c as u32) < 0x20
                || c == '\u{7f}'
            {
                '_'
            } else {
                c
            }
        })
        .collect();

    let trimmed = cleaned.trim().trim_end_matches(['.', ' ']);
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        return "upload.bin".to_string();
    }

    let (stem_raw, ext_raw) = match trimmed.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() && !e.is_empty() && e.len() <= 16 => (s, Some(e)),
        _ => (trimmed, None),
    };

    let stem_clean = stem_raw.trim_end_matches(['.', ' ']);
    let mut stem = if stem_clean.is_empty() {
        "upload".to_string()
    } else {
        stem_clean.to_string()
    };

    if is_windows_reserved_name(&stem) {
        stem = format!("_{stem}");
    }

    let max_total = 120usize;
    let ext_suffix = ext_raw.map(|e| format!(".{e}")).unwrap_or_default();
    let max_stem = max_total.saturating_sub(ext_suffix.len()).max(1);
    if stem.len() > max_stem {
        let mut end = max_stem;
        while end > 0 && !stem.is_char_boundary(end) {
            end -= 1;
        }
        stem.truncate(end);
        let s_trim = stem.trim_end_matches(['.', ' ']);
        if s_trim.is_empty() {
            stem = "upload".to_string();
        } else if s_trim.len() != stem.len() {
            stem = s_trim.to_string();
        }
    }

    format!("{stem}{ext_suffix}")
}

fn is_windows_reserved_name(stem: &str) -> bool {
    let upper = stem.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

fn build_preview(paragraphs: &[ParagraphItem], max_chars: usize) -> String {
    let mut out = String::new();
    for (p_idx, p) in paragraphs.iter().enumerate() {
        if p_idx > 0 && !out.is_empty() {
            out.push(' ');
        }
        for (w_idx, w) in p.words.iter().enumerate() {
            if w_idx > 0 && !w.join && !out.is_empty() {
                out.push(' ');
            }
            out.push_str(&w.text);
            if out.chars().count() >= max_chars {
                let mut truncated: String = out.chars().take(max_chars).collect();
                truncated.push('…');
                return truncated;
            }
        }
    }
    out
}

pub fn round3(v: f32) -> f64 {
    if !v.is_finite() {
        return 0.0;
    }
    ((v as f64) * 1000.0).round() / 1000.0
}

/// Converts UNIX epoch seconds into `(year, month, day, hour, minute, second)` UTC.
pub fn utc_ymdhms(epoch_secs: u64) -> (i64, u32, u32, u32, u32, u32) {
    let days = (epoch_secs / 86_400) as i64;
    let sod = (epoch_secs % 86_400) as u32;
    let hour = sod / 3600;
    let min = (sod % 3600) / 60;
    let sec = sod % 60;

    // Howard Hinnant's civil-from-days algorithm
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365; // [0, 399]
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    let year = y + if m <= 2 { 1 } else { 0 };
    (year, m as u32, d as u32, hour, min, sec)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_data_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "tinyasr_tool_storage_test_{}_{}",
            tag,
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn sanitize_windows_filenames() {
        assert_eq!(sanitize_filename("../../evil\\dir/lecture: 1?.mp4"), "lecture_ 1_.mp4");
        assert_eq!(sanitize_filename("CON.mp4"), "_CON.mp4");
        assert_eq!(sanitize_filename("lpt3.wav"), "_lpt3.wav");
        assert_eq!(sanitize_filename("..."), "upload.bin");
        assert_eq!(sanitize_filename("Лекция по ИИ (2026).mkv"), "Лекция по ИИ (2026).mkv");

        let long_name = format!("{}.mp4", "а".repeat(100));
        let sanitized = sanitize_filename(&long_name);
        assert!(sanitized.len() <= 120);
        assert!(sanitized.ends_with(".mp4"));
    }

    #[test]
    fn unix_timestamp_conversion_known_dates() {
        assert_eq!(utc_ymdhms(0), (1970, 1, 1, 0, 0, 0));
        assert_eq!(utc_ymdhms(1_700_000_000), (2023, 11, 14, 22, 13, 20));
    }

    #[test]
    fn storage_lifecycle_recovery_and_delete() {
        let dir = temp_data_dir("lifecycle");
        let media_file = dir.join("source_local.wav");
        fs::write(&media_file, b"RIFF").expect("write dummy local file");

        let storage = Storage::open(&dir).expect("open storage");
        let (id1, ts1) = storage.next_id_and_timestamp();
        let (id2, ts2) = storage.next_id_and_timestamp();
        assert_ne!(id1, id2);

        let uploaded_path = storage.media_dest_path(&id1, "test.mp3");
        fs::write(&uploaded_path, b"MP3").expect("write uploaded file");
        let compat_file = storage.cache_dir().join(format!("{id1}_compat.mp3"));
        fs::write(&compat_file, b"COMPAT").expect("write compat cache");

        let rec1 = HistoryRecord {
            meta: HistorySummary {
            id: id1.clone(),
            title: "test.mp3".to_string(),
            created_at: ts1,
            source_path: uploaded_path.to_string_lossy().into_owned(),
            source_kind: "uploaded".to_string(),
            media_type: "audio".to_string(),
            lang: "ru".to_string(),
            lang_mode: "auto".to_string(),
            lang_prob: Some(0.95),
            duration_secs: None,
            processed_secs: 1.5,
            processing_secs: 0.3,
            speed_x: Some(5.0),
            status: "processing".to_string(),
            error: None,
                ..Default::default()
            },
            paragraphs: vec![ParagraphItem {
                start: 0.1,
                end: 1.2,
                lang: None,
                words: vec![
                    WordItem {
                        text: "Привет".to_string(),
                        start: 0.1,
                        end: 0.6,
                        join: false,
                    },
                    WordItem {
                        text: "мир".to_string(),
                        start: 0.7,
                        end: 1.2,
                        join: false,
                    },
                ],
            }],
            ..Default::default()
        };

        let rec2 = HistoryRecord {
            meta: HistorySummary {
            id: id2.clone(),
            title: "local.wav".to_string(),
            created_at: ts2,
            source_path: media_file.to_string_lossy().into_owned(),
            source_kind: "local".to_string(),
            media_type: "audio".to_string(),
            lang: "en".to_string(),
            lang_mode: "en".to_string(),
            lang_prob: None,
            duration_secs: Some(12.0),
            processed_secs: 12.0,
            processing_secs: 1.0,
            speed_x: Some(12.0),
            status: "done".to_string(),
            error: None,
                ..Default::default()
            },
            paragraphs: vec![],
            ..Default::default()
        };

        storage.insert(&rec1).expect("insert rec1");
        storage.insert(&rec2).expect("insert rec2");
        drop(storage);

        // Reopen storage: rec1 was "processing" -> recovered to "interrupted"
        let reopened = Storage::open(&dir).expect("reopen");
        let loaded1 = reopened.get(&id1).expect("get id1");
        assert_eq!(loaded1.status, "interrupted");
        assert!(loaded1.source_exists());

        // Delete uploaded record removes json, cache, and uploaded media
        reopened.delete(&id1).expect("delete id1");
        assert!(!uploaded_path.exists());
        assert!(!compat_file.exists());
        assert!(!reopened.history_dir().join(format!("{id1}.json")).exists());

        // Delete local record removes json, keeps user's local file intact!
        reopened.delete(&id2).expect("delete id2");
        assert!(media_file.exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn dynamic_source_exists_reflects_disk_state() {
        let dir = temp_data_dir("source_exists");
        let local_file = dir.join("clip.mp4");
        fs::write(&local_file, b"data").expect("write clip");

        let storage = Storage::open(&dir).expect("open");
        let (id, ts) = storage.next_id_and_timestamp();
        storage
            .insert(&HistoryRecord {
            meta: HistorySummary {
                id: id.clone(),
                title: "clip.mp4".to_string(),
                created_at: ts,
                source_path: local_file.to_string_lossy().into_owned(),
                source_kind: "local".to_string(),
                media_type: "video".to_string(),
                lang: "ru".to_string(),
                lang_mode: "ru".to_string(),
                lang_prob: None,
                duration_secs: Some(5.0),
                processed_secs: 5.0,
                processing_secs: 1.0,
                speed_x: Some(5.0),
                status: "done".to_string(),
                error: None,
                ..Default::default()
            },
            paragraphs: vec![],
            ..Default::default()
        })
            .expect("insert");

        assert!(storage.get(&id).unwrap().source_exists());
        fs::remove_file(&local_file).expect("remove clip");
        assert!(!storage.get(&id).unwrap().source_exists());
        assert!(!storage.list_summaries()[0].source_exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn update_record_does_not_resurrect_deleted_record() {
        let dir = temp_data_dir("no_resurrect");
        let storage = Storage::open(&dir).expect("open");
        let (id, ts) = storage.next_id_and_timestamp();
        let rec = HistoryRecord {
            meta: HistorySummary {
            id: id.clone(),
            title: "race.wav".to_string(),
            created_at: ts,
            source_path: dir.join("race.wav").to_string_lossy().into_owned(),
            source_kind: "local".to_string(),
            media_type: "audio".to_string(),
            lang: "ru".to_string(),
            lang_mode: "auto".to_string(),
            lang_prob: None,
            duration_secs: Some(4.0),
            processed_secs: 1.0,
            processing_secs: 0.2,
            speed_x: Some(5.0),
            status: "processing".to_string(),
            error: None,
                ..Default::default()
            },
            paragraphs: vec![],
            ..Default::default()
        };

        storage.insert(&rec).expect("insert");
        storage.delete(&id).expect("delete");
        assert!(!storage.history_dir().join(format!("{id}.json")).exists());

        let mut late_update = rec;
        late_update.status = "done".to_string();
        late_update.processed_secs = 4.0;
        storage
            .update_record(&late_update)
            .expect("update after delete returns Ok");

        assert!(storage.get(&id).is_none());
        assert!(storage.list_summaries().is_empty());
        assert!(!storage.history_dir().join(format!("{id}.json")).exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn list_reads_old_and_new_files_alike() {
        let dir = temp_data_dir("formats");
        fs::create_dir_all(dir.join("history")).unwrap();
        // A file of an earlier version: no counters, fields in a different order.
        let old = r#"{"id":"old","title":"a.mp4","created_at":"2026-12-28T00:00:00Z","source_path":"","source_exists":false,"status":"done","error":null,"paragraphs":[{"start":0,"end":1.5,"words":[{"text":"Привет,","start":0,"end":0.5,"join":false},{"text":"\"paragraphs\":[","start":0.5,"end":1.5,"join":false}]}]}"#;
        fs::write(dir.join("history/old.json"), old).unwrap();

        let storage = Storage::open(&dir).unwrap();
        let rec = storage.get("old").expect("old record");
        assert_eq!((rec.word_count, rec.para_count), (2, 1));
        assert!(rec.preview.starts_with("Привет,"));

        let mut renamed = rec.clone();
        renamed.peaks = vec![0, 127, 255];
        renamed.meta.title = "название, \"paragraphs\":[ в кавычках".to_string();
        storage.update_record(&renamed).unwrap();
        drop(storage);

        let storage = Storage::open(&dir).unwrap();
        assert_eq!(storage.summary("old").unwrap(), renamed.meta);
        assert_eq!(storage.get("old").unwrap(), renamed);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn compact_form_keeps_words_times_and_joins() {
        let word = |text: &str, start, end, join| WordItem { text: text.into(), start, end, join };
        let rec = HistoryRecord {
            paragraphs: vec![ParagraphItem {
                start: 10.0,
                end: 11.5,
                lang: Some("ru".into()),
                words: vec![word("Да", 10.0, 10.25, false), word(",", 10.25, 10.3, true), word("ок.", 11.0, 11.5, false)],
            }],
            ..Default::default()
        };
        let json = rec.to_compact_json();
        assert!(json.ends_with(r#""paragraphs":[{"s":10,"e":11.5,"l":"ru","w":["Да",",","ок."],"t":[0,250,250,300,1000,1500],"j":[1]}]}"#), "{json}");
        assert!(parse_json(&json).is_ok());
    }

    #[test]
    fn relinked_file_is_never_deleted_with_the_record() {
        let dir = temp_data_dir("relink");
        let storage = Storage::open(&dir).unwrap();
        let own = dir.join("media").join("mine.wav");
        fs::write(&own, b"RIFF").unwrap();
        let rec = HistoryRecord {
            meta: HistorySummary { id: "r".into(), title: "t".into(), source_kind: "uploaded".into(), ..Default::default() },
            ..Default::default()
        };
        storage.insert(&rec).unwrap();
        storage.update_meta("r", None, Some(own.to_string_lossy().into_owned())).unwrap();
        storage.delete("r").unwrap();
        assert!(own.exists());
        let _ = fs::remove_dir_all(&dir);
    }
}
