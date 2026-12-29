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
    AsrJobFailure, Engines, JobSpec, NewWordDelta, Progress, TranscriptionObserver, compute_speed_x, fixed_languages,
    run_transcription_job,
};
use crate::config::Config;
use crate::edit::retime;
use crate::ffmpeg::PcmKillHandle;
use crate::json::write_escaped_string;
use crate::live::{LiveObserver, LiveSpec, listen};
use crate::platform::KeepAwake;
use crate::storage::{
    HistoryRecord, HistorySummary, ParagraphItem, Storage, StorageError, WordItem, apply_meta, round3, to_hex,
};
use crate::wav::WavFile;

/// How often unfinished text is written to disk.
const SAVE_EVERY: Duration = Duration::from_secs(5);
/// How many times in a row interrupted work is continued automatically. If the program crashes on the same
/// file every time, the person decides what to do next.
const MAX_AUTO_RESUMES: u32 = 3;
/// Events held for a slow reader. If it falls behind it is disconnected; it reconnects and reads everything again.
const EVENT_BACKLOG: usize = 2048;
/// A microphone recording shorter than this and without words was started by accident, s.
const ACCIDENTAL: f32 = 1.5;

/// `item`: details of a recording changed, `removed`: it was deleted, `chunk`: new words,
/// `progress`: moved forward, `partial`: words from the microphone that are not final yet, `engine`: the model has
/// loaded or failed to load.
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

/// The recording from the microphone. There is only one microphone, so there is at most one such recording.
struct Mic {
    id: String,
    sound: mpsc::Sender<Vec<f32>>,
    wav: WavFile,
    /// How many samples have arrived since the button was pressed.
    received: usize,
}

/// What the last correction changed, to be able to take it back.
struct Before {
    id: String,
    index: usize,
    para: ParagraphItem,
    removed: bool,
}

type Listener = Box<dyn Fn(Notice) + Send + Sync>;

pub struct JobManager {
    cfg: Config,
    storage: Arc<Storage>,
    engine: OnceLock<Result<Engines, String>>,
    mic: Mutex<Option<Mic>>,
    before: Mutex<Option<Before>>,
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
            mic: Mutex::default(),
            before: Mutex::default(),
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
            .name("tool-worker".to_string())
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

    pub(crate) fn publish(&self, name: &'static str, data: String) {
        let event = Event { name, data: data.into() };
        lock(&self.subscribers).retain(|tx| tx.try_send(event.clone()).is_ok());
    }

    fn publish_item(&self, meta: &HistorySummary) {
        self.publish("item", meta.to_json());
    }

    pub(crate) fn notify(&self, notice: Notice) {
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

    /// Something is being transcribed or waits for its turn.
    pub fn is_busy(&self) -> bool {
        !lock(&self.active).is_empty()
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
        rec.edits = 0;
        if let Some(mode) = lang_mode {
            rec.lang_mode = mode;
        }
        Ok(self.launch(rec))
    }

    fn resume_interrupted(&self) {
        for id in self.storage.take_interrupted() {
            let Ok(mut rec) = self.idle_record(&id) else { continue };
            if rec.source_kind == "mic" {
                // The length in the header may be out of date: opening the file corrects it.
                let _ = WavFile::open(Path::new(&rec.source_path));
            }
            if rec.auto_resumes < MAX_AUTO_RESUMES {
                rec.auto_resumes += 1;
                self.launch(prepare_resume(rec));
            }
        }
    }

    pub fn cancel(&self, id: &str) -> bool {
        if self.stop_mic(id) {
            return true;
        }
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
        self.stop_mic(id);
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
        // Closes the file; what was said last will be transcribed next time.
        lock(&self.mic).take();
        let active: Vec<Arc<Job>> = lock(&self.active).values().cloned().collect();
        for job in active {
            lock(&job.rec).auto_resumes = 0;
            self.save(&job);
            job.halt();
        }
    }

    // --- Corrections ---

    /// Replaces the text of a paragraph. An empty text removes it: then the second value is `None`.
    /// `was` is the text the person saw: if it is different now, nothing is changed.
    pub fn edit(
        &self,
        id: &str,
        index: usize,
        was: &str,
        text: &str,
    ) -> Result<(HistorySummary, Option<ParagraphItem>), JobError> {
        let mut before = lock(&self.before);
        let mut rec = self.record_to_edit(id)?;
        let Some(old) = rec.paragraphs.get(index).filter(|p| p.text() == was).cloned() else {
            return Err(StorageError::InvalidInput("The text has changed, open the recording again".to_string()).into());
        };
        let new = retime(&old, text);
        match &new {
            Some(para) => rec.paragraphs[index] = para.clone(),
            None => {
                rec.paragraphs.remove(index);
            }
        }
        let meta = self.save_edited(rec)?;
        *before = Some(Before { id: id.to_string(), index, para: old, removed: new.is_none() });
        Ok((meta, new))
    }

    /// Takes the last correction back.
    pub fn undo_edit(&self, id: &str) -> Result<HistorySummary, JobError> {
        let mut before = lock(&self.before);
        let mut rec = self.record_to_edit(id)?;
        let Some(b) = before.take_if(|b| b.id == id && b.index <= rec.paragraphs.len()) else {
            return Err(StorageError::InvalidInput("There is nothing to undo".to_string()).into());
        };
        if b.removed {
            rec.paragraphs.insert(b.index, b.para);
        } else if let Some(para) = rec.paragraphs.get_mut(b.index) {
            *para = b.para;
        }
        self.save_edited(rec)
    }

    fn record_to_edit(&self, id: &str) -> Result<HistoryRecord, JobError> {
        if self.job(id).is_some() {
            return Err(JobError::Busy);
        }
        Ok(self.storage.get(id).ok_or_else(|| StorageError::NotFound(id.to_string()))?)
    }

    fn save_edited(&self, mut rec: HistoryRecord) -> Result<HistorySummary, JobError> {
        rec.edits += 1;
        rec.refresh_counts();
        self.storage.update_record(&rec)?;
        self.publish_item(&rec.meta);
        Ok(rec.meta)
    }

    // --- Microphone ---

    /// Starts a recording from the microphone or continues the one with this `id`. The sound comes to [`Self::mic_sound`].
    pub fn start_mic(self: &Arc<Self>, id: Option<&str>, title: &str, lang_mode: String) -> Result<HistorySummary, JobError> {
        let mut mic = lock(&self.mic);
        if mic.is_some() {
            return Err(JobError::Busy);
        }
        let mut rec = match id {
            Some(id) => {
                let rec = self.idle_record(id)?;
                if rec.source_kind != "mic" {
                    return Err(StorageError::InvalidInput("Only a microphone recording can be continued".to_string()).into());
                }
                rec
            }
            None => {
                let (id, created_at) = self.storage.next_id_and_timestamp();
                let path = self.storage.media_dest_path(&id, "microphone.wav");
                HistoryRecord {
                    meta: HistorySummary {
                        id,
                        title: title.trim().chars().take(200).collect(),
                        created_at,
                        source_path: path.to_string_lossy().into_owned(),
                        source_kind: "mic".to_string(),
                        media_type: "audio".to_string(),
                        ..Default::default()
                    },
                    ..Default::default()
                }
            }
        };
        let wav = WavFile::open(Path::new(&rec.source_path)).map_err(StorageError::Io)?;
        let offset = wav.secs();
        rec.status = "recording".to_string();
        rec.error = None;
        rec.lang_mode = lang_mode;
        rec.duration_secs = Some(offset);
        rec.processed_secs = offset;
        if id.is_none() {
            self.storage.insert(&rec)?;
        }

        let meta = rec.meta.clone();
        let job = Job::new(rec);
        lock(&self.active).insert(meta.id.clone(), Arc::clone(&job));
        self.save(&job);
        self.publish_item(&meta);
        let (sound, heard) = mpsc::channel();
        *mic = Some(Mic { id: meta.id.clone(), sound, wav, received: 0 });
        drop(mic);

        let mgr = Arc::clone(self);
        thread::Builder::new()
            .name("tool-live".to_string())
            .spawn(move || mgr.listen(&job, offset, &heard))
            .expect("failed to spawn the live thread");
        Ok(meta)
    }

    /// Sound from the page: 16 kHz, mono, 16 bits. `at` is the number of samples sent before it: a piece sent twice
    /// is not added twice.
    pub fn mic_sound(&self, id: &str, at: usize, pcm: &[u8]) -> Result<(), JobError> {
        let mut mic = lock(&self.mic);
        let Some(mic) = mic.as_mut().filter(|m| m.id == id) else {
            return Err(StorageError::NotFound(id.to_string()).into());
        };
        let known = mic.received.saturating_sub(at).min(pcm.len() / 2);
        let fresh = &pcm[known * 2..pcm.len() / 2 * 2];
        if fresh.is_empty() {
            return Ok(());
        }
        mic.wav.write(fresh).map_err(StorageError::Io)?;
        mic.received += fresh.len() / 2;
        let samples = fresh.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]]) as f32 / 32768.0).collect();
        let _ = mic.sound.send(samples);
        Ok(())
    }

    /// The microphone is off. The last words are transcribed and the recording becomes an ordinary one.
    pub fn stop_mic(&self, id: &str) -> bool {
        lock(&self.mic).take_if(|m| m.id == id).is_some()
    }

    fn listen(&self, job: &Arc<Job>, offset: f32, sound: &Receiver<Vec<f32>>) {
        let _awake = KeepAwake::new();
        let (id, lang_mode, done, peaks) = {
            let rec = lock(&job.rec);
            (rec.id.clone(), rec.lang_mode.clone(), rec.paragraphs.clone(), rec.peaks.clone())
        };
        let engine = self.engine.wait().as_ref().map_err(Clone::clone).and_then(|e| e.for_live(&lang_mode));
        let outcome = match engine {
            Err(e) => Err(AsrJobFailure::Failed(e)),
            Ok(engine) => {
                let spec = LiveSpec { langs: fixed_languages(&lang_mode), done: &done, offset, peaks: &peaks };
                let observer = Observer { mgr: self, job, started: Instant::now(), spent_before: 0.0 };
                catch_unwind(AssertUnwindSafe(|| listen(&engine, &spec, sound, &observer)))
                    .unwrap_or_else(|_| Err(AsrJobFailure::Failed("Internal recognition error".to_string())))
            }
        };
        if self.closing.load(Ordering::SeqCst) {
            return;
        }
        // The page may have disappeared without a word.
        self.stop_mic(&id);

        let empty = {
            let mut rec = lock(&job.rec);
            rec.status = "done".to_string();
            match outcome {
                Ok(res) => {
                    rec.lang = res.lang;
                    rec.duration_secs = Some(res.total);
                    rec.processed_secs = res.total;
                    rec.peaks = res.peaks;
                }
                Err(AsrJobFailure::Cancelled) => {}
                Err(AsrJobFailure::Failed(msg)) => {
                    rec.status = "error".to_string();
                    rec.error = Some(msg);
                }
            }
            rec.status == "done" && rec.word_count == 0 && rec.duration_secs.unwrap_or(0.0) < ACCIDENTAL
        };
        if empty {
            let _ = self.delete(&id);
        } else {
            self.finish(job, &id);
            let rec = lock(&job.rec);
            let progress = Progress {
                processed_secs: rec.processed_secs,
                total_secs: rec.duration_secs,
                peaks: Some(rec.peaks.clone()),
                ..Default::default()
            };
            self.publish("progress", progress_json(&id, &progress));
        }
    }

    // --- Work ---

    fn work(self: Arc<Self>) {
        let loaded = catch_unwind(AssertUnwindSafe(|| Engines::load(&self.cfg)))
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

    fn run(&self, engines: &Result<Engines, String>, job: &Arc<Job>, id: &str) {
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
        let engine = engines.as_ref().map_err(Clone::clone).and_then(|e| e.for_files(&start.lang_mode));
        let outcome = match engine {
            Err(e) => Err(AsrJobFailure::Failed(e)),
            Ok(engine) => {
                let spec = JobSpec {
                    source: Path::new(&start.source_path),
                    lang_mode: &start.lang_mode,
                    done: &start.paragraphs,
                    resume_secs: start.processed_secs,
                    peaks: &start.peaks,
                };
                catch_unwind(AssertUnwindSafe(|| run_transcription_job(&self.cfg, &engine, &spec, &observer)))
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
        if self.job.stop.load(Ordering::SeqCst) {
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

impl LiveObserver for Observer<'_> {
    fn is_cancelled(&self) -> bool {
        self.job.stop.load(Ordering::SeqCst)
    }

    fn on_text(&self, words: &[NewWordDelta], settled: f32, total: f32) {
        let progress = Progress { processed_secs: settled, total_secs: Some(total), ..Default::default() };
        {
            let mut rec = lock(&self.job.rec);
            let json = chunk_json(&rec, words, &progress);
            append_words(&mut rec, words);
            rec.processed_secs = settled;
            rec.duration_secs = Some(total);
            self.mgr.publish("chunk", json);
        }
        if lock(&self.job.saving).elapsed() >= SAVE_EVERY && !self.mgr.closing.load(Ordering::SeqCst) {
            self.mgr.save(self.job);
        }
    }

    fn on_partial(&self, words: &[NewWordDelta], total: f32) {
        let mut json = String::from("{\"id\":");
        write_escaped_string(&lock(&self.job.rec).id, &mut json);
        let _ = write!(json, ",\"total_secs\":{}", round3(total));
        write_runs(&mut json, words);
        json.push('}');
        self.mgr.publish("partial", json);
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
fn chunk_json(rec: &HistoryRecord, new_words: &[NewWordDelta], progress: &Progress) -> String {
    let mut out = String::from("{\"id\":");
    write_escaped_string(&rec.id, &mut out);
    let _ = write!(out, ",\"base\":{}", rec.word_count);
    write_progress_fields(&mut out, progress);
    write_runs(&mut out, new_words);
    out.push('}');
    out
}

/// Every run holds the words of one paragraph `p` in the same compact form as the whole transcript.
fn write_runs(out: &mut String, new_words: &[NewWordDelta]) {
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
    out.push(']');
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
