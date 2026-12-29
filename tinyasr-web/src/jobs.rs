//! The transcription queue and the events for the interface.

use std::collections::{HashMap, VecDeque};
use std::fmt::Write as _;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use crate::asr::{
    AsrEngine, AsrJobFailure, JobSpec, NewWordDelta, Progress, TranscriptionObserver, compute_speed_x,
    run_transcription_job,
};
use crate::config::Config;
use crate::ffmpeg::PcmKillHandle;
use crate::json::write_escaped_string;
use crate::platform::KeepAwake;
use crate::storage::{
    HistoryRecord, HistorySummary, ParagraphItem, Storage, StorageError, WordItem, apply_meta, round3, to_hex,
};

/// How often unfinished text is written to disk.
const SAVE_EVERY: Duration = Duration::from_secs(5);
/// How many times in a row interrupted work is continued automatically. If the program crashes on the same
/// file every time, the person decides what to do next.
const MAX_AUTO_RESUMES: u32 = 3;
/// Events held for a slow reader. If it falls behind it is disconnected; it reconnects and reads everything again.
const EVENT_BACKLOG: usize = 2048;

/// `item`: details of a recording changed, `removed`: it was deleted, `chunk`: new words,
/// `progress`: moved forward, `engine`: the model has loaded or failed to load.
#[derive(Debug, Clone)]
pub struct Event {
    pub name: &'static str,
    pub data: Arc<str>,
}

/// What the window shows on the taskbar.
#[derive(Debug, Clone, PartialEq)]
pub enum Notice {
    Progress(Option<f32>),
    Finished { title: String, ok: bool },
    Idle,
}

#[derive(Debug)]
pub enum JobError {
    Busy,
    Storage(StorageError),
}

impl From<StorageError> for JobError {
    fn from(e: StorageError) -> Self {
        JobError::Storage(e)
    }
}

struct Job {
    rec: Mutex<HistoryRecord>,
    stop: AtomicBool,
    kill: Mutex<Option<PcmKillHandle>>,
    /// Held from taking a snapshot of a recording until its file is written, so that an old snapshot never lands on a new one.
    saving: Mutex<Instant>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Job {
    fn new(rec: HistoryRecord) -> Arc<Self> {
        Arc::new(Self {
            rec: Mutex::new(rec),
            stop: AtomicBool::new(false),
            kill: Mutex::new(None),
            saving: Mutex::new(Instant::now()),
        })
    }

    fn halt(&self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = lock(&self.kill).take() {
            handle.kill();
        }
    }
}

type Listener = Box<dyn Fn(Notice) + Send + Sync>;

pub struct JobManager {
    cfg: Config,
    storage: Arc<Storage>,
    engine: OnceLock<Result<AsrEngine, String>>,
    active: Mutex<HashMap<String, Arc<Job>>>,
    queue: Mutex<VecDeque<String>>,
    queue_cv: Condvar,
    subscribers: Mutex<Vec<SyncSender<Event>>>,
    listener: OnceLock<Listener>,
    closing: AtomicBool,
}

impl JobManager {
    pub fn start(cfg: Config, storage: Arc<Storage>) -> Arc<Self> {
        let mgr = Arc::new(Self {
            cfg,
            storage,
            engine: OnceLock::new(),
            active: Mutex::default(),
            queue: Mutex::default(),
            queue_cv: Condvar::new(),
            subscribers: Mutex::default(),
            listener: OnceLock::new(),
            closing: AtomicBool::new(false),
        });
        mgr.resume_interrupted();

        let worker = Arc::clone(&mgr);
        thread::Builder::new()
            .name("fenek-worker".to_string())
            .spawn(move || worker.work())
            .expect("failed to spawn ASR worker thread");
        mgr
    }

    /// `None` while the model is loading.
    pub fn engine_state(&self) -> Option<Result<(), &str>> {
        self.engine.get().map(|r| r.as_ref().map(|_| ()).map_err(String::as_str))
    }

    pub fn set_listener(&self, listener: impl Fn(Notice) + Send + Sync + 'static) {
        let _ = self.listener.set(Box::new(listener));
    }

    // --- Events ---

    pub fn subscribe(&self) -> Receiver<Event> {
        let (tx, rx) = mpsc::sync_channel(EVENT_BACKLOG);
        lock(&self.subscribers).push(tx);
        rx
    }

    fn publish(&self, name: &'static str, data: String) {
        let event = Event { name, data: data.into() };
        lock(&self.subscribers).retain(|tx| tx.try_send(event.clone()).is_ok());
    }

    fn publish_item(&self, meta: &HistorySummary) {
        self.publish("item", meta.to_json());
    }

    fn notify(&self, notice: Notice) {
        if let Some(listener) = self.listener.get() {
            listener(notice);
        }
    }

    // --- Recordings ---

    fn job(&self, id: &str) -> Option<Arc<Job>> {
        lock(&self.active).get(id).cloned()
    }

    pub fn summary(&self, id: &str) -> Option<HistorySummary> {
        match self.job(id) {
            Some(job) => Some(lock(&job.rec).meta.clone()),
            None => self.storage.summary(id),
        }
    }

    pub fn get_record(&self, id: &str) -> Option<HistoryRecord> {
        match self.job(id) {
            Some(job) => Some(lock(&job.rec).clone()),
            None => self.storage.get(id),
        }
    }

    pub fn list_summaries(&self) -> Vec<HistorySummary> {
        let mut list = self.storage.list_summaries();
        let active: Vec<Arc<Job>> = lock(&self.active).values().cloned().collect();
        for job in active {
            let live = lock(&job.rec).meta.clone();
            if let Some(item) = list.iter_mut().find(|m| m.id == live.id) {
                *item = live;
            }
        }
        list
    }

    fn save(&self, job: &Job) {
        let mut saved_at = lock(&job.saving);
        let (meta, json) = {
            let rec = lock(&job.rec);
            (rec.meta.clone(), rec.to_disk_json())
        };
        if let Err(e) = self.storage.write(meta, &json) {
            eprintln!("could not save the recording: {e}");
        }
        *saved_at = Instant::now();
    }

    // --- Control ---

    pub fn add(
        &self,
        id: String,
        created_at: String,
        title: String,
        source_path: String,
        source_kind: &str,
        lang_mode: String,
    ) -> Result<HistorySummary, StorageError> {
        let rec = HistoryRecord {
            meta: HistorySummary {
                id,
                title,
                created_at,
                source_path,
                source_kind: source_kind.to_string(),
                media_type: "audio".to_string(),
                lang_mode,
                status: "queued".to_string(),
                ..Default::default()
            },
            ..Default::default()
        };
        self.storage.insert(&rec)?;
        Ok(self.launch(rec))
    }

    fn launch(&self, mut rec: HistoryRecord) -> HistorySummary {
        rec.meta.status = "queued".to_string();
        rec.meta.error = None;
        let meta = rec.meta.clone();
        let job = Job::new(rec);
        lock(&self.active).insert(meta.id.clone(), Arc::clone(&job));
        self.save(&job);
        self.publish_item(&meta);
        lock(&self.queue).push_back(meta.id.clone());
        self.queue_cv.notify_one();
        meta
    }

    /// A recording that can be sent to work again.
    fn idle_record(&self, id: &str) -> Result<HistoryRecord, JobError> {
        if self.job(id).is_some() {
            return Err(JobError::Busy);
        }
        let rec = self.storage.get(id).ok_or_else(|| StorageError::NotFound(id.to_string()))?;
        if !rec.source_exists() {
            return Err(StorageError::SourceMissing(rec.source_path.clone()).into());
        }
        Ok(rec)
    }

    /// Continues from where it stopped; the finished text stays.
    pub fn resume(&self, id: &str) -> Result<HistorySummary, JobError> {
        let rec = self.idle_record(id)?;
        Ok(self.launch(prepare_resume(rec)))
    }

    /// Transcribes from scratch, possibly in another language.
    pub fn restart(&self, id: &str, lang_mode: Option<String>) -> Result<HistorySummary, JobError> {
        let mut rec = self.idle_record(id)?;
        rec.paragraphs.clear();
        rec.refresh_counts();
        rec.processed_secs = 0.0;
        rec.processing_secs = 0.0;
        rec.speed_x = None;
        rec.lang_prob = None;
        rec.lang = String::new();
        if let Some(mode) = lang_mode {
            rec.lang_mode = mode;
        }
        Ok(self.launch(rec))
    }

    fn resume_interrupted(&self) {
        for id in self.storage.take_interrupted() {
            let Ok(mut rec) = self.idle_record(&id) else { continue };
            if rec.auto_resumes < MAX_AUTO_RESUMES {
                rec.auto_resumes += 1;
                self.launch(prepare_resume(rec));
            }
        }
    }

    pub fn cancel(&self, id: &str) -> bool {
        let Some(job) = self.job(id) else {
            return self.storage.summary(id).is_some();
        };
        job.halt();
        // Its turn has not come yet: cancel at once, without waiting for other work.
        let was_queued = {
            let mut rec = lock(&job.rec);
            let queued = rec.status == "queued";
            if queued {
                rec.status = "cancelled".to_string();
            }
            queued
        };
        if was_queued {
            self.finish(&job, id);
        }
        true
    }

    pub fn delete(&self, id: &str) -> Result<(), StorageError> {
        if let Some(job) = lock(&self.active).remove(id) {
            job.halt();
        }
        self.storage.delete(id)?;
        self.publish("removed", format!("{{\"id\":{}}}", crate::json::escape_json(id)));
        Ok(())
    }

    pub fn update_meta(
        &self,
        id: &str,
        title: Option<String>,
        source_path: Option<String>,
    ) -> Result<HistorySummary, StorageError> {
        let meta = match self.job(id) {
            Some(job) => {
                let meta = {
                    let mut rec = lock(&job.rec);
                    apply_meta(&mut rec, title, source_path)?;
                    rec.meta.clone()
                };
                self.save(&job);
                meta
            }
            None => self.storage.update_meta(id, title, source_path)?.meta,
        };
        self.publish_item(&meta);
        Ok(meta)
    }

    /// The program is closing: save unfinished work so that it can be continued next time.
    pub fn shutdown(&self) {
        self.closing.store(true, Ordering::SeqCst);
        let active: Vec<Arc<Job>> = lock(&self.active).values().cloned().collect();
        for job in active {
            lock(&job.rec).auto_resumes = 0;
            self.save(&job);
            job.halt();
        }
    }

    // --- Work ---

    fn work(self: Arc<Self>) {
        let loaded = catch_unwind(AssertUnwindSafe(|| AsrEngine::load(&self.cfg)))
            .unwrap_or_else(|_| Err("Could not load the recognition model".to_string()));
        let engine = self.engine.get_or_init(|| loaded);
        self.publish("engine", engine_json(self.engine_state()));

        loop {
            let id = {
                let mut queue = lock(&self.queue);
                loop {
                    if let Some(id) = queue.pop_front() {
                        break id;
                    }
                    queue = self.queue_cv.wait(queue).unwrap_or_else(|e| e.into_inner());
                }
            };
            let Some(job) = self.job(&id) else { continue };
            self.run(engine, &job, &id);
            if lock(&self.queue).is_empty() {
                self.notify(Notice::Idle);
            }
        }
    }

    fn run(&self, engine: &Result<AsrEngine, String>, job: &Arc<Job>, id: &str) {
        let start = {
            let mut rec = lock(&job.rec);
            if rec.status != "queued" || job.stop.load(Ordering::SeqCst) {
                return;
            }
            rec.status = "processing".to_string();
            self.publish_item(&rec.meta);
            rec.clone()
        };
        self.notify(Notice::Progress(None));
        let _awake = KeepAwake::new();

        let observer = Observer {
            mgr: self,
            job,
            started: Instant::now(),
            spent_before: start.processing_secs,
        };
        let outcome = match engine {
            Err(e) => Err(AsrJobFailure::Failed(e.clone())),
            Ok(engine) => {
                let spec = JobSpec {
                    source: Path::new(&start.source_path),
                    lang_mode: &start.lang_mode,
                    done: &start.paragraphs,
                    resume_secs: start.processed_secs,
                    peaks: &start.peaks,
                };
                catch_unwind(AssertUnwindSafe(|| run_transcription_job(&self.cfg, engine, &spec, &observer)))
                    .unwrap_or_else(|_| Err(AsrJobFailure::Failed("Internal recognition error".to_string())))
            }
        };
        if self.closing.load(Ordering::SeqCst) {
            return;
        }

        let finished = {
            let mut rec = lock(&job.rec);
            rec.auto_resumes = 0;
            match outcome {
                Ok(res) => {
                    rec.lang = res.lang;
                    rec.duration_secs = res.duration_secs;
                    rec.processed_secs = res.processed_secs;
                    rec.processing_secs = start.processing_secs + res.processing_secs;
                    rec.speed_x = compute_speed_x(rec.processed_secs, rec.processing_secs);
                    rec.peaks = res.peaks;
                    rec.status = "done".to_string();
                    Some((rec.title.clone(), true))
                }
                Err(AsrJobFailure::Cancelled) => {
                    rec.status = "cancelled".to_string();
                    None
                }
                Err(AsrJobFailure::Failed(msg)) => {
                    rec.status = "error".to_string();
                    rec.error = Some(msg);
                    Some((rec.title.clone(), false))
                }
            }
        };
        self.finish(job, id);
        if let Some((title, ok)) = finished {
            self.notify(Notice::Finished { title, ok });
        }
    }

    /// Saves the result, releases the recording and only then reports: by that moment it can already be started again.
    fn finish(&self, job: &Arc<Job>, id: &str) {
        self.save(job);
        {
            let mut active = lock(&self.active);
            if active.get(id).is_some_and(|a| Arc::ptr_eq(a, job)) {
                active.remove(id);
            }
        }
        if let Some(meta) = self.storage.summary(id) {
            self.publish_item(&meta);
        }
    }
}

fn prepare_resume(mut rec: HistoryRecord) -> HistoryRecord {
    // Earlier versions detected the language once per recording and did not write it to paragraphs.
    if let Some(lang) = Some(rec.lang.clone()).filter(|l| matches!(l.as_str(), "ru" | "en" | "uk")) {
        for p in rec.paragraphs.iter_mut().filter(|p| p.lang.is_none()) {
            p.lang = Some(lang.clone());
        }
    }
    // Everything transcribed past the mark will be transcribed again.
    let from = rec.processed_secs;
    for p in &mut rec.paragraphs {
        p.words.retain(|w| w.start < from);
        if let Some(last) = p.words.last() {
            p.end = last.end;
        }
    }
    rec.paragraphs.retain(|p| !p.words.is_empty());
    rec.refresh_counts();
    rec
}

struct Observer<'a> {
    mgr: &'a JobManager,
    job: &'a Arc<Job>,
    started: Instant,
    spent_before: f32,
}

impl Observer<'_> {
    fn advance(&self, rec: &mut HistoryRecord, progress: &Progress) {
        rec.processed_secs = progress.processed_secs;
        rec.processing_secs = self.spent_before + self.started.elapsed().as_secs_f32();
        rec.speed_x = progress.speed_x;
        if let Some(peaks) = &progress.peaks {
            rec.peaks = peaks.clone();
        }
    }

    fn notify(&self, progress: &Progress) {
        let part = progress.total_secs.filter(|t| *t > 0.0).map(|t| (progress.processed_secs / t).clamp(0.0, 1.0));
        self.mgr.notify(Notice::Progress(part));
    }
}

impl TranscriptionObserver for Observer<'_> {
    fn is_cancelled(&self) -> bool {
        self.job.stop.load(Ordering::SeqCst)
    }

    fn set_ffmpeg_kill(&self, handle: Option<PcmKillHandle>) {
        *lock(&self.job.kill) = handle;
        // It may have been stopped just before this.
        if self.is_cancelled() {
            self.job.halt();
        }
    }

    fn on_meta(&self, lang: &str, lang_prob: Option<f32>, media_type: &str, total_secs: Option<f32>) {
        let mut rec = lock(&self.job.rec);
        if rec.lang.is_empty() {
            rec.lang = lang.to_string();
            rec.lang_prob = lang_prob;
        }
        rec.media_type = media_type.to_string();
        rec.duration_secs = total_secs;
        self.mgr.publish_item(&rec.meta);
    }

    fn on_chunk(&self, new_words: &[NewWordDelta], progress: &Progress) {
        {
            let mut rec = lock(&self.job.rec);
            // Under the same lock as the text: the snapshot of a recording and the events never diverge.
            let json = chunk_json(&rec, new_words, progress);
            append_words(&mut rec, new_words);
            self.advance(&mut rec, progress);
            self.mgr.publish("chunk", json);
        }
        self.notify(progress);
        if lock(&self.job.saving).elapsed() >= SAVE_EVERY && !self.mgr.closing.load(Ordering::SeqCst) {
            self.mgr.save(self.job);
        }
    }

    fn on_progress(&self, progress: &Progress) {
        {
            let mut rec = lock(&self.job.rec);
            self.advance(&mut rec, progress);
            self.mgr.publish("progress", progress_json(&rec.id, progress));
        }
        self.notify(progress);
    }
}

fn append_words(rec: &mut HistoryRecord, new_words: &[NewWordDelta]) {
    for d in new_words {
        if d.para_idx >= rec.paragraphs.len() {
            rec.paragraphs.push(ParagraphItem {
                start: d.para_start,
                end: d.para_end,
                lang: d.para_lang.clone(),
                words: Vec::new(),
            });
        }
        if let Some(p) = rec.paragraphs.last_mut() {
            p.end = d.para_end;
            p.words.push(d.word.clone());
        }
    }
    rec.meta.word_count += new_words.len();
    rec.meta.para_count = rec.paragraphs.len();
    rec.refresh_preview();
}

// --- Event payloads ---

fn write_progress_fields(out: &mut String, progress: &Progress) {
    let opt = |v: Option<f32>| v.filter(|n| n.is_finite()).map_or("null".to_string(), |n| round3(n).to_string());
    let _ = write!(
        out,
        ",\"processed_secs\":{},\"total_secs\":{},\"speed_x\":{}",
        round3(progress.processed_secs),
        opt(progress.total_secs),
        opt(progress.speed_x)
    );
    if let Some(peaks) = &progress.peaks {
        let _ = write!(out, ",\"peaks\":\"{}\"", to_hex(peaks));
    }
}

fn progress_json(id: &str, progress: &Progress) -> String {
    let mut out = String::from("{\"id\":");
    write_escaped_string(id, &mut out);
    write_progress_fields(&mut out, progress);
    out.push('}');
    out
}

/// New words. `base` is how many words there were before them: the interface uses it to spot a repeat or a gap.
/// Every run holds the words of one paragraph `p` in the same compact form as the whole transcript.
fn chunk_json(rec: &HistoryRecord, new_words: &[NewWordDelta], progress: &Progress) -> String {
    let mut out = String::from("{\"id\":");
    write_escaped_string(&rec.id, &mut out);
    let _ = write!(out, ",\"base\":{}", rec.word_count);
    write_progress_fields(&mut out, progress);
    out.push_str(",\"runs\":[");
    for (i, run) in new_words.chunk_by(|a, b| a.para_idx == b.para_idx).enumerate() {
        let last = &run[run.len() - 1];
        let part = ParagraphItem {
            start: last.para_start,
            end: last.para_end,
            lang: last.para_lang.clone(),
            words: run.iter().map(|d| d.word.clone()).collect::<Vec<WordItem>>(),
        };
        let _ = write!(out, "{}{{\"p\":{},", if i > 0 { "," } else { "" }, last.para_idx);
        let mut body = String::new();
        part.write_compact(&mut body);
        out.push_str(&body[1..]);
    }
    out.push_str("]}");
    out
}

pub fn engine_json(state: Option<Result<(), &str>>) -> String {
    let mut out = format!("{{\"ready\":{},\"error\":", matches!(state, Some(Ok(()))));
    match state {
        Some(Err(e)) => write_escaped_string(e, &mut out),
        _ => out.push_str("null"),
    }
    out.push('}');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json::{JsonValue, parse_json};

    fn delta(para_idx: usize, text: &str, start: f32, join: bool) -> NewWordDelta {
        NewWordDelta {
            para_idx,
            para_start: para_idx as f32 * 10.0,
            para_end: start + 0.5,
            para_lang: Some("ru".into()),
            word: WordItem { text: text.into(), start, end: start + 0.5, join },
        }
    }

    #[test]
    fn chunk_groups_words_by_paragraph_and_counts_base() {
        let mut rec = HistoryRecord::default();
        rec.meta.id = "x".into();
        append_words(&mut rec, &[delta(0, "Первое", 0.0, false)]);
        let new = [delta(0, ".", 0.5, true), delta(1, "Второе", 10.0, false), delta(1, "слово", 11.0, false)];
        let json = parse_json(&chunk_json(&rec, &new, &Progress { processed_secs: 12.0, ..Default::default() })).unwrap();

        assert_eq!(json.get("base").and_then(JsonValue::as_u64), Some(1));
        let runs = json.get("runs").and_then(JsonValue::as_array).unwrap();
        assert_eq!(runs.len(), 2);
        assert_eq!(runs[0].get("p").and_then(JsonValue::as_u64), Some(0));
        assert_eq!(runs[0].get("j").and_then(JsonValue::as_array).unwrap().len(), 1);
        assert_eq!(runs[1].get("w").and_then(JsonValue::as_array).unwrap().len(), 2);

        append_words(&mut rec, &new);
        assert_eq!((rec.word_count, rec.para_count), (4, 2));
        assert_eq!(rec.preview, "Первое. Второе слово");
    }

    #[test]
    fn resume_drops_words_past_the_mark_and_fills_language() {
        let mut rec = HistoryRecord::default();
        append_words(&mut rec, &[delta(0, "а", 0.0, false), delta(0, "б", 5.0, false), delta(1, "в", 10.0, false)]);
        for p in &mut rec.paragraphs {
            p.lang = None;
        }
        rec.lang = "en".into();
        rec.processed_secs = 4.0;
        let rec = prepare_resume(rec);
        assert_eq!((rec.para_count, rec.word_count), (1, 1));
        assert_eq!(rec.paragraphs[0].lang.as_deref(), Some("en"));
        assert_eq!(rec.paragraphs[0].end, 0.5);
    }
}
