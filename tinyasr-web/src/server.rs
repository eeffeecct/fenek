//! Local server: interface pages, recordings, media files. Listens to this computer only.

use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::Duration;

use crate::asr::validate_lang_mode;
use crate::config::{Config, normalize_path};
use crate::export;
use crate::http::{
    HttpReadError, Request, Response, SseWriter, read_body_bytes, read_request, stream_body_to_file,
};
use crate::jobs::{JobError, JobManager, engine_json};
use crate::json::{JsonValue, escape_json, parse_json};
use crate::lang::{self, tr};
use crate::languages;
use crate::media::{MediaCache, mime_type_for_path, serve_file_with_range};
use crate::notes::{self, NoteTaker};
use crate::platform::{self, DialogBusy, MEDIA_EXTENSIONS};
use crate::search::SearchIndex;
use crate::storage::{HistoryRecord, Storage, StorageError, sanitize_filename};

/// A new copy of the program recognises a running one by this mark. Earlier versions answer with it too,
/// so it does not change along with the name: otherwise two copies would write to the same folder.
pub const APP_ID: &str = "tinyasr-web";

const ASSETS: &[(&str, &str, &str)] = &[
    ("index.html", "text/html; charset=utf-8", include_str!("../web/index.html")),
    ("styles.css", "text/css; charset=utf-8", include_str!("../web/styles.css")),
    ("app.js", JS, include_str!("../web/app.js")),
    ("lang.js", JS, include_str!("../web/lang.js")),
    ("mic.js", JS, include_str!("../web/mic.js")),
    ("mic-worklet.js", JS, include_str!("../web/mic-worklet.js")),
    ("notes.js", JS, include_str!("../web/notes.js")),
    ("player.js", JS, include_str!("../web/player.js")),
    ("sidebar.js", JS, include_str!("../web/sidebar.js")),
    ("theme.js", JS, include_str!("../web/theme.js")),
    ("transcript.js", JS, include_str!("../web/transcript.js")),
    ("ui.js", JS, include_str!("../web/ui.js")),
    ("util.js", JS, include_str!("../web/util.js")),
];
const JS: &str = "text/javascript; charset=utf-8";
const MAX_JSON_BODY_BYTES: usize = 1024 * 1024;
/// Two minutes of sound from the microphone: that much can pile up only if the computer froze.
const MAX_SOUND_BYTES: usize = 120 * 32_000;
/// No more than this many files are taken from one folder.
const MAX_FOLDER_FILES: usize = 500;

/// A request to the program window that came through the server from a second launch.
type ShowWindow = Box<dyn Fn() + Send + Sync>;

pub struct Server {
    cfg: Config,
    port: u16,
    storage: Arc<Storage>,
    jobs: Arc<JobManager>,
    notes: Arc<NoteTaker>,
    media: MediaCache,
    search: SearchIndex,
    show_window: OnceLock<ShowWindow>,
}

impl Server {
    pub fn new(cfg: Config, port: u16, storage: Arc<Storage>, jobs: Arc<JobManager>) -> Arc<Self> {
        let notes = NoteTaker::start(Arc::clone(&jobs), storage.data_dir(), cfg.llm_dir());
        Arc::new(Self {
            cfg,
            port,
            storage,
            jobs,
            notes,
            media: MediaCache::default(),
            search: SearchIndex::default(),
            show_window: OnceLock::new(),
        })
    }

    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}/", self.port)
    }

    pub fn on_show_window(&self, f: impl Fn() + Send + Sync + 'static) {
        let _ = self.show_window.set(Box::new(f));
    }

    pub fn run(self: Arc<Self>, listener: TcpListener) {
        for incoming in listener.incoming() {
            match incoming {
                Ok(stream) => {
                    let server = Arc::clone(&self);
                    thread::spawn(move || server.handle(stream));
                }
                Err(e) => eprintln!("accept error: {e}"),
            }
        }
    }

    /// Puts files in the queue. Folders are opened one level deep.
    pub fn add_files(&self, paths: &[PathBuf], lang_mode: &str) -> Response {
        let mut items = Vec::new();
        let mut errors = Vec::new();
        for path in expand_folders(paths) {
            let path = normalize_path(&path);
            let shown = path.to_string_lossy().into_owned();
            if !path.is_file() {
                errors.push((shown, "File not found".to_string()));
                continue;
            }
            let title = path.file_name().map_or_else(|| shown.clone(), |n| n.to_string_lossy().into_owned());
            let (id, created_at) = self.storage.next_id_and_timestamp();
            match self.jobs.add(id, created_at, title, shown.clone(), "local", lang_mode.to_string()) {
                Ok(meta) => items.push(meta.to_json()),
                Err(e) => errors.push((shown, e.to_string())),
            }
        }
        let errors: Vec<String> = errors
            .iter()
            .map(|(p, m)| format!("{{\"path\":{},\"message\":{}}}", escape_json(p), escape_json(m)))
            .collect();
        let status = if items.is_empty() { 404 } else { 202 };
        Response::json(status, format!("{{\"items\":[{}],\"errors\":[{}]}}", items.join(","), errors.join(",")))
    }

    /// A foreign page in the browser must not read transcripts or start work: check
    /// that the request is addressed to us and comes from our own page.
    fn is_trusted(&self, req: &Request) -> bool {
        let ours = |host: &str| {
            host.rsplit_once(':').is_some_and(|(name, port)| {
                matches!(name, "127.0.0.1" | "localhost") && port.parse() == Ok(self.port)
            })
        };
        req.header("Host").is_some_and(ours)
            && req.header("Origin").is_none_or(|o| o.strip_prefix("http://").is_some_and(ours))
    }

    fn handle(&self, mut stream: TcpStream) {
        let _ = stream.set_nodelay(true);
        let (req, mut leftover) = match read_request(&mut stream) {
            Ok(r) => r,
            Err(HttpReadError::Eof) => return,
            Err(e) => {
                let status = if matches!(e, HttpReadError::HeaderTooLarge) { 413 } else { 400 };
                let _ = json_error(status, "bad_request", &e.to_string()).write_ignoring_disconnect(&mut stream);
                return;
            }
        };

        if !self.is_trusted(&req) {
            let _ = json_error(403, "forbidden", "Request from another page").write_ignoring_disconnect(&mut stream);
            return;
        }

        if let Some(code) = req.header("X-UI-Language") {
            lang::choose(code);
        }

        let path = req.path.clone();
        let segments: Vec<&str> = path.split('/').skip(1).collect();
        let head = req.method == "HEAD";
        let method = if head { "GET" } else { req.method.as_str() };

        let resp = match (method, segments.as_slice()) {
            ("GET", ["api", "events"]) => return self.stream_events(stream),
            ("GET", ["api", "media", id]) => match self.media_path(id, req.query_param("compat") == Some("1")) {
                Ok(file) => return serve_file(&mut stream, &req, &file, head),
                Err(resp) => resp,
            },
            ("GET", ["api", "thumb", id]) => match self.thumb_path(id) {
                Ok(file) => return serve_file(&mut stream, &req, &file, head),
                Err(resp) => resp,
            },
            ("GET", [name]) => self.asset(name, head),
            ("POST", ["api", "jobs"]) => self.upload(&mut stream, &mut leftover, &req),
            ("POST", ["api", "mic", id, "sound"]) => {
                match read_body_bytes(&mut stream, &mut leftover, req.content_length, MAX_SOUND_BYTES) {
                    Ok(pcm) => {
                        let at = req.query_param("at").and_then(|n| n.parse().ok()).unwrap_or(0);
                        self.jobs.mic_sound(id, at, &pcm).map_or_else(|e| job_error(&e), |()| ok())
                    }
                    Err(e) => json_error(400, "bad_body", &e.to_string()),
                }
            }
            ("GET" | "DELETE", _) => self.route(method, &segments, &req, &JsonValue::Null),
            _ => match read_json(&mut stream, &mut leftover, &req) {
                Ok(body) => self.route(method, &segments, &req, &body),
                Err(resp) => resp,
            },
        };
        let _ = resp.write_ignoring_disconnect(&mut stream);
    }

    fn route(&self, method: &str, segments: &[&str], req: &Request, body: &JsonValue) -> Response {
        let text = |key: &str| body.get(key).and_then(JsonValue::as_str);
        match (method, segments) {
            ("GET", ["api", "health"]) => self.health(),
            ("GET", ["api", "history"]) => {
                let items: Vec<String> = self.jobs.list_summaries().iter().map(|m| m.to_json()).collect();
                Response::json(200, format!("{{\"items\":[{}]}}", items.join(",")))
            }
            ("GET", ["api", "search"]) => self.find(req.query_param("q").unwrap_or("")),
            ("POST", ["api", "show"]) => {
                if let Some(show) = self.show_window.get() {
                    show();
                }
                Response::json(200, format!("{{\"window\":{}}}", self.show_window.get().is_some()))
            }
            ("POST", ["api", "pick-file"]) => match platform::pick_media_files() {
                Ok(paths) => {
                    let list: Vec<String> = paths.iter().map(|p| escape_json(&p.to_string_lossy())).collect();
                    Response::json(200, format!("{{\"paths\":[{}]}}", list.join(",")))
                }
                Err(DialogBusy) => dialog_busy(),
            },
            ("POST", ["api", "jobs", "local"]) => {
                let mut paths: Vec<PathBuf> = body
                    .get("paths")
                    .and_then(JsonValue::as_array)
                    .unwrap_or_default()
                    .iter()
                    .filter_map(JsonValue::as_str)
                    .map(PathBuf::from)
                    .collect();
                paths.extend(text("path").filter(|p| !p.trim().is_empty()).map(|p| PathBuf::from(p.trim())));
                if paths.is_empty() {
                    return json_error(400, "missing_path", "No files given");
                }
                match validate_lang_mode(text("lang").unwrap_or("auto")) {
                    Ok(lang) => self.add_files(&paths, &lang),
                    Err(e) => json_error(400, "invalid_lang", &e),
                }
            }
            ("POST", ["api", "jobs", id, "cancel"]) => {
                if self.jobs.cancel(id) { ok() } else { not_found(id) }
            }
            ("POST", ["api", "jobs", id, "resume"]) => job_response(self.jobs.resume(id)),
            ("POST", ["api", "jobs", id, "restart"]) => match text("lang").map(validate_lang_mode).transpose() {
                Ok(lang) => job_response(self.jobs.restart(id, lang)),
                Err(e) => json_error(400, "invalid_lang", &e),
            },
            ("GET", ["api", "languages"]) => Response::json(200, languages::to_json(&self.cfg.models_dir)),
            ("POST", ["api", "mic"]) => match validate_lang_mode(text("lang").unwrap_or("auto")) {
                Ok(lang) => job_response(self.jobs.start_mic(text("id"), text("title").unwrap_or("Recording"), lang)),
                Err(e) => json_error(400, "invalid_lang", &e),
            },
            ("POST", ["api", "mic", id, "stop"]) => {
                if self.jobs.stop_mic(id) { ok() } else { not_found(id) }
            }
            ("POST", ["api", "history", id, "edit"]) => {
                let index = body.get("p").and_then(JsonValue::as_u64);
                let (Some(index), Some(was), Some(new)) = (index, text("was"), text("text")) else {
                    return json_error(400, "invalid_input", "A paragraph, its text and the new text are required");
                };
                match self.jobs.edit(id, index as usize, was, new) {
                    Ok((meta, para)) => {
                        let mut out = format!("{{\"item\":{},\"para\":", meta.to_json());
                        match para {
                            Some(p) => p.write_compact(&mut out),
                            None => out.push_str("null"),
                        }
                        out.push('}');
                        Response::json(200, out)
                    }
                    Err(e) => job_error(&e),
                }
            }
            ("POST", ["api", "history", id, "undo"]) => {
                self.jobs.undo_edit(id).map_or_else(|e| job_error(&e), |meta| Response::json(200, meta.to_json()))
            }
            ("GET", ["api", "history", id]) => match self.jobs.get_record(id) {
                Some(rec) if req.query_param("compact") == Some("1") => Response::json(200, rec.to_compact_json()),
                Some(rec) => Response::json(200, rec.to_api_json()),
                None => not_found(id),
            },
            ("PATCH", ["api", "history", id]) => {
                let (title, source) = (text("title").map(str::to_string), text("source_path").map(str::to_string));
                if title.is_none() && source.is_none() {
                    return json_error(400, "invalid_input", "A title or a file path is required");
                }
                match self.jobs.update_meta(id, title, source) {
                    Ok(meta) => Response::json(200, meta.to_json()),
                    Err(e) => storage_error(&e),
                }
            }
            ("DELETE", ["api", "history", id]) => match self.jobs.delete(id) {
                Ok(()) => {
                    self.notes.forget(id);
                    ok()
                }
                Err(e) => storage_error(&e),
            },
            ("GET", ["api", "notes", id]) => {
                self.notes.to_json(id).map_or_else(|| not_found(id), |state| Response::json(200, state))
            }
            ("POST", ["api", "notes", id]) => {
                let again = body.get("again").and_then(JsonValue::as_bool).unwrap_or(false);
                let picked = text("lang").filter(|l| *l != "auto");
                let lang = picked.and_then(notes::known);
                if lang.is_none() && picked.is_some() {
                    return json_error(400, "invalid_language", "Notes can be written in Russian or English");
                }
                self.notes.make(id, lang, again).map_or_else(|e| job_error(&e), |state| Response::json(202, state))
            }
            ("POST", ["api", "notes", id, "stop"]) => {
                self.notes.stop(id);
                ok()
            }
            ("GET", ["api", "history", id, "export"]) => self.export(id, req.query_param("format").unwrap_or("txt")),
            ("POST", ["api", "history", id, "save"]) => self.save_as(id, text("format").unwrap_or("txt")),
            ("POST", ["api", "history", id, "reveal"]) => match self.jobs.summary(id) {
                Some(meta) if meta.source_exists() => {
                    platform::reveal_in_explorer(Path::new(&meta.source_path));
                    ok()
                }
                Some(meta) => storage_error(&StorageError::SourceMissing(meta.source_path)),
                None => not_found(id),
            },
            _ => json_error(404, "not_found", "No such address"),
        }
    }

    fn asset(&self, name: &str, head_only: bool) -> Response {
        let name = if name.is_empty() { "index.html" } else { name };
        let Some((file, mime, embedded)) = ASSETS.iter().find(|(f, _, _)| *f == name) else {
            return json_error(404, "not_found", "No such address");
        };
        let mut bytes = self
            .cfg
            .dev_web
            .as_ref()
            .and_then(|dir| fs::read(dir.join(file)).ok())
            .unwrap_or_else(|| embedded.as_bytes().to_vec());
        if *file == "index.html" && lang::system() == "ru" {
            // The page is written in English and translates itself.
            bytes = String::from_utf8_lossy(&bytes).replacen("<html lang=\"en\">", "<html lang=\"ru\">", 1).into_bytes();
        }
        let len = bytes.len().to_string();
        Response::bytes(200, mime, if head_only { Vec::new() } else { bytes })
            .with_header("Content-Length", len)
            .with_header("Cache-Control", "no-store")
    }

    fn health(&self) -> Response {
        Response::json(
            200,
            format!(
                "{{\"ok\":true,\"app\":\"{APP_ID}\",\"version\":\"{}\",\"tinyasr_version\":{},\"port\":{},\"window\":{},\
                 \"ffmpeg\":{},\"ffprobe\":{},\"engine\":{}}}",
                env!("CARGO_PKG_VERSION"),
                tinyasr::version(),
                self.port,
                self.show_window.get().is_some(),
                self.cfg.ffmpeg_bin.is_file(),
                self.cfg.ffprobe_bin.is_file(),
                engine_json(self.jobs.engine_state()),
            ),
        )
    }

    fn stream_events(&self, stream: TcpStream) {
        // Subscribe before sending headers: nothing that happens after opening is lost.
        let events = self.jobs.subscribe();
        let Ok(mut sse) = SseWriter::start(stream) else { return };
        if !matches!(sse.send_event("engine", &engine_json(self.jobs.engine_state())), Ok(true)) {
            return;
        }
        loop {
            let sent = match events.recv_timeout(Duration::from_secs(15)) {
                Ok(event) => sse.send_event(event.name, &event.data),
                Err(RecvTimeoutError::Timeout) => sse.send_comment("keepalive"),
                Err(RecvTimeoutError::Disconnected) => return,
            };
            if !matches!(sent, Ok(true)) {
                return;
            }
        }
    }

    fn find(&self, query: &str) -> Response {
        let hits = self.search.search(query, &self.jobs.list_summaries(), |id| self.jobs.get_record(id));
        let items: Vec<String> = hits
            .iter()
            .map(|(id, h)| {
                format!(
                    "{{\"id\":{},\"count\":{},\"secs\":{},\"before\":{},\"found\":{},\"after\":{}}}",
                    escape_json(id), h.count, h.secs, escape_json(&h.before), escape_json(&h.found), escape_json(&h.after)
                )
            })
            .collect();
        Response::json(200, format!("{{\"items\":[{}]}}", items.join(",")))
    }

    fn upload(&self, stream: &mut TcpStream, leftover: &mut Vec<u8>, req: &Request) -> Response {
        let lang_mode = match validate_lang_mode(req.query_param("lang").unwrap_or("auto")) {
            Ok(l) => l,
            Err(msg) => return json_error(400, "invalid_lang", &msg),
        };
        let Some(length) = req.content_length.filter(|n| *n > 0) else {
            return json_error(400, "empty_body", "The file is empty");
        };
        let file_name = req.query_param("filename").unwrap_or("upload.bin");
        let (id, created_at) = self.storage.next_id_and_timestamp();
        let dest = self.storage.media_dest_path(&id, file_name);
        let saved = stream_body_to_file(stream, leftover, length, &dest).map_err(|e| e.to_string()).and_then(|_| {
            let path = dest.to_string_lossy().into_owned();
            self.jobs
                .add(id, created_at, sanitize_filename(file_name), path, "uploaded", lang_mode)
                .map_err(|e| e.to_string())
        });
        match saved {
            Ok(meta) => Response::json(202, format!("{{\"items\":[{}],\"errors\":[]}}", meta.to_json())),
            Err(e) => {
                let _ = fs::remove_file(&dest);
                json_error(500, "upload_failed", &format!("Could not save the file: {e}"))
            }
        }
    }

    fn export(&self, id: &str, format: &str) -> Response {
        let Some(rec) = self.jobs.get_record(id) else { return not_found(id) };
        let Some(file) = self.file_for(&rec, format) else { return unknown_format() };
        Response::bytes(200, file.mime, file.content.into_bytes())
            .with_header("Cache-Control", "no-store")
            .with_content_disposition_attachment(&file.name)
    }

    fn save_as(&self, id: &str, format: &str) -> Response {
        let Some(rec) = self.jobs.get_record(id) else { return not_found(id) };
        let Some(file) = self.file_for(&rec, format) else { return unknown_format() };
        match platform::pick_save_path(&file.name, file.kind, file.ext) {
            Err(DialogBusy) => dialog_busy(),
            Ok(None) => Response::json(200, "{\"path\":null}"),
            Ok(Some(path)) => match fs::write(&path, file.content) {
                Ok(()) => Response::json(200, format!("{{\"path\":{}}}", escape_json(&path.to_string_lossy()))),
                Err(e) => json_error(500, "save_failed", &format!("Could not save the file: {e}")),
            },
        }
    }

    fn file_for(&self, rec: &HistoryRecord, format: &str) -> Option<ExportFile> {
        if format != "notes" {
            return ExportFile::build(rec, format);
        }
        let title = ExportFile::stem(&rec.title);
        Some(ExportFile {
            name: format!("{title}{}.md", tr(" - notes", " - конспект")),
            mime: "text/markdown; charset=utf-8",
            kind: "Markdown",
            ext: "md",
            content: notes::to_markdown(&title, &self.notes.get(&rec.id)?),
        })
    }

    fn media_path(&self, id: &str, compat: bool) -> Result<PathBuf, Response> {
        let meta = self.jobs.summary(id).ok_or_else(|| not_found(id))?;
        let source = PathBuf::from(&meta.source_path);
        if !source.is_file() {
            return Err(storage_error(&StorageError::SourceMissing(meta.source_path)));
        }
        if !compat {
            return Ok(source);
        }
        self.media
            .compat(&self.cfg, self.storage.cache_dir(), id, &source, &meta.media_type, meta.duration_secs)
            .map_err(|e| json_error(500, "compat_failed", &e))
    }

    fn thumb_path(&self, id: &str) -> Result<PathBuf, Response> {
        let meta = self.jobs.summary(id).ok_or_else(|| not_found(id))?;
        if meta.media_type != "video" {
            return Err(json_error(404, "no_picture", "The recording has no video"));
        }
        self.media
            .thumbnail(&self.cfg, self.storage.cache_dir(), id, Path::new(&meta.source_path), meta.duration_secs)
            .map_err(|e| json_error(404, "no_picture", &e))
    }
}

struct ExportFile {
    name: String,
    mime: &'static str,
    kind: &'static str,
    ext: &'static str,
    content: String,
}

impl ExportFile {
    fn build(rec: &HistoryRecord, format: &str) -> Option<Self> {
        let (content, ext, kind, mime) = match format {
            "txt" => (export::to_txt(rec), "txt", tr("Text", "Текст"), "text/plain; charset=utf-8"),
            "timed" => (export::to_timed_txt(rec), "txt", tr("Text", "Текст"), "text/plain; charset=utf-8"),
            "srt" => (export::to_srt(rec), "srt", tr("SRT subtitles", "Субтитры SRT"), "application/x-subrip; charset=utf-8"),
            "vtt" => (export::to_vtt(rec), "vtt", tr("WebVTT subtitles", "Субтитры WebVTT"), "text/vtt; charset=utf-8"),
            _ => return None,
        };
        Some(Self { name: format!("{}.{ext}", Self::stem(&rec.title)), mime, kind, ext, content })
    }

    /// The title without the extension of the source file, fit for a file name.
    fn stem(title: &str) -> String {
        let title = sanitize_filename(title);
        // In "Lecture 1. Introduction" the dot belongs to the title, it is not a file extension.
        match title.rsplit_once('.') {
            Some((stem, e)) if MEDIA_EXTENSIONS.contains(&e.to_ascii_lowercase().as_str()) => stem.to_string(),
            _ => title,
        }
    }
}

/// Port for the server: the given one or the nearest free one.
pub fn bind(start_port: u16, strict: bool) -> Result<(TcpListener, u16), String> {
    let last = if strict { start_port } else { start_port.saturating_add(20) };
    for port in start_port..=last {
        if let Ok(listener) = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], port))) {
            return Ok((listener, port));
        }
    }
    Err(format!("{}: {start_port}–{last}", tr("Other programs are using these ports", "Порты заняты другими программами")))
}

/// A request to a running copy of the program. `None` if nobody is on the port or it is not us.
pub fn call_running(port: u16, method: &str, path: &str, body: &str) -> Option<JsonValue> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_millis(300)).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(3))).ok()?;
    stream.set_write_timeout(Some(Duration::from_secs(3))).ok()?;
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(req.as_bytes()).ok()?;
    let mut resp = String::new();
    stream.read_to_string(&mut resp).ok()?;
    parse_json(resp.split_once("\r\n\r\n")?.1).ok()
}

fn expand_folders(paths: &[PathBuf]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for path in paths {
        let Ok(entries) = fs::read_dir(path) else {
            out.push(path.clone());
            continue;
        };
        let mut inside: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
                p.is_file() && MEDIA_EXTENSIONS.contains(&ext.as_str())
            })
            .take(MAX_FOLDER_FILES)
            .collect();
        inside.sort();
        out.extend(inside);
    }
    out
}

fn read_json(stream: &mut TcpStream, leftover: &mut Vec<u8>, req: &Request) -> Result<JsonValue, Response> {
    let body = read_body_bytes(stream, leftover, req.content_length, MAX_JSON_BODY_BYTES)
        .map_err(|e| json_error(400, "bad_body", &e.to_string()))?;
    if body.is_empty() {
        return Ok(JsonValue::Null);
    }
    std::str::from_utf8(&body)
        .map_err(|e| e.to_string())
        .and_then(|t| parse_json(t).map_err(|e| e.to_string()))
        .map_err(|e| json_error(400, "invalid_json", &e))
}

fn serve_file(stream: &mut TcpStream, req: &Request, path: &Path, head_only: bool) {
    if let Err(e) = serve_file_with_range(stream, path, req.header("Range"), mime_type_for_path(path), head_only) {
        eprintln!("could not send {}: {e}", path.display());
    }
}

fn ok() -> Response {
    Response::json(200, "{\"ok\":true}")
}

fn json_error(status: u16, code: &str, message: &str) -> Response {
    Response::json(status, format!("{{\"error\":{},\"message\":{}}}", escape_json(code), escape_json(message)))
}

fn not_found(id: &str) -> Response {
    storage_error(&StorageError::NotFound(id.to_string()))
}

fn dialog_busy() -> Response {
    json_error(409, "already_open", "A file dialog is already open")
}

fn unknown_format() -> Response {
    json_error(400, "invalid_format", "Unknown format: expected txt, timed, srt, vtt or notes")
}

fn storage_error(e: &StorageError) -> Response {
    let (status, code) = match e {
        StorageError::NotFound(_) => (404, "not_found"),
        StorageError::SourceMissing(_) => (404, "source_missing"),
        StorageError::InvalidInput(_) => (400, "invalid_input"),
        StorageError::Io(_) => (500, "storage_error"),
    };
    let message = e.to_string();
    let mut chars = message.chars();
    let message = chars.next().map_or(String::new(), |c| c.to_uppercase().chain(chars).collect());
    json_error(status, code, &message)
}

fn job_response(res: Result<crate::storage::HistorySummary, JobError>) -> Response {
    match res {
        Ok(meta) => Response::json(202, meta.to_json()),
        Err(e) => job_error(&e),
    }
}

fn job_error(e: &JobError) -> Response {
    match e {
        JobError::Busy => json_error(409, "busy", "The recording is still being transcribed"),
        JobError::Storage(e) => storage_error(e),
    }
}
