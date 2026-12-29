use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use fenek::config::{FALLBACK_FFMPEG, normalize_path, resolve_tool};
use fenek::json::{JsonValue, parse_json};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = normalize_path(&std::env::temp_dir().join(format!(
            "{prefix}_{}_{}",
            std::process::id(),
            seq
        )));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self { path: dir }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct ServerHandle {
    child: Child,
    port: u16,
}

impl ServerHandle {
    fn spawn(data_dir: &Path) -> Self {
        let port = pick_free_port();
        let bin = PathBuf::from(env!("CARGO_BIN_EXE_fenek"));
        let models_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../tinyasr/models");

        let child = Command::new(&bin)
            .args([
                "--port",
                &port.to_string(),
                "--strict-port",
                "--serve",
                "--models-dir",
            ])
            .arg(models_dir)
            .arg("--data-dir")
            .arg(data_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn fenek");

        let handle = Self { child, port };
        handle.wait_healthy(Duration::from_secs(20));
        handle
    }

    fn wait_healthy(&self, timeout: Duration) {
        let start = Instant::now();
        while start.elapsed() < timeout {
            if let Ok(resp) = http_request(self.port, "GET", "/api/health", &[], &[]) {
                if resp.status == 200 {
                    return;
                }
            }
            thread::sleep(Duration::from_millis(100));
        }
        panic!("fenek failed health check on port {}", self.port);
    }

    fn stop(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for ServerHandle {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn pick_free_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    listener.local_addr().expect("local addr").port()
}

struct HttpResp {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl HttpResp {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .rev()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    fn body_str(&self) -> &str {
        std::str::from_utf8(&self.body).expect("utf-8 response body")
    }

    fn json(&self) -> JsonValue {
        parse_json(self.body_str()).expect("valid json response")
    }
}

fn http_request(
    port: u16,
    method: &str,
    target: &str,
    extra_headers: &[(&str, &str)],
    body: &[u8],
) -> std::io::Result<HttpResp> {
    let mut stream = TcpStream::connect(("127.0.0.1", port))?;
    stream.set_read_timeout(Some(Duration::from_secs(60)))?;
    stream.set_write_timeout(Some(Duration::from_secs(30)))?;

    let mut req = format!("{method} {target} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n");
    if !body.is_empty() || matches!(method, "POST" | "PATCH" | "PUT") {
        req.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    for (k, v) in extra_headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("Connection: close\r\n\r\n");

    stream.write_all(req.as_bytes())?;
    if !body.is_empty() {
        stream.write_all(body)?;
    }
    stream.flush()?;

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw)?;

    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| std::io::Error::other("missing HTTP header terminator"))?;
    let head = std::str::from_utf8(&raw[..split])
        .map_err(|e| std::io::Error::other(format!("non-utf8 headers: {e}")))?;
    let body_bytes = raw[split + 4..].to_vec();

    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or("");
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| std::io::Error::other(format!("bad status line: {status_line}")))?;

    let mut headers = Vec::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
    }

    Ok(HttpResp {
        status,
        headers,
        body: body_bytes,
    })
}

#[derive(Debug)]
struct SseEvent {
    event: String,
    data: JsonValue,
}

/// The shared stream of events. Opened before the work starts, otherwise its beginning can be missed.
struct EventStream {
    reader: BufReader<TcpStream>,
}

impl EventStream {
    fn open(port: u16) -> Self {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect SSE");
        stream.set_read_timeout(Some(Duration::from_secs(90))).expect("set SSE read timeout");
        let req = format!("GET /api/events HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n");
        stream.write_all(req.as_bytes()).expect("write SSE request");
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line).expect("read SSE status");
        assert!(line.contains("200 OK"), "unexpected SSE status: {line}");
        while line != "\r\n" {
            line.clear();
            assert!(reader.read_line(&mut line).expect("read SSE header") > 0);
        }
        Self { reader }
    }

    fn next(&mut self) -> SseEvent {
        let mut event = String::new();
        let mut data = String::new();
        loop {
            let mut line = String::new();
            assert!(self.reader.read_line(&mut line).expect("read SSE line") > 0, "SSE closed");
            let line = line.trim_end();
            if let Some(rest) = line.strip_prefix("event: ") {
                event = rest.to_string();
            } else if let Some(rest) = line.strip_prefix("data: ") {
                data = rest.to_string();
            } else if line.is_empty() && !data.is_empty() {
                let data = parse_json(&data).unwrap_or_else(|e| panic!("invalid SSE JSON ({e}): {data}"));
                return SseEvent { event, data };
            }
        }
    }

    /// Events of a recording until it is finished; the last one is an `item` with the final state.
    fn until_finished(&mut self, id: &str) -> Vec<SseEvent> {
        let mut out = Vec::new();
        loop {
            let ev = self.next();
            if text(&ev.data, "id") != id {
                continue;
            }
            let last = ev.event == "item" && !matches!(text(&ev.data, "status"), "queued" | "processing");
            out.push(ev);
            if last {
                return out;
            }
        }
    }
}

fn text<'a>(json: &'a JsonValue, key: &str) -> &'a str {
    json.get(key).and_then(JsonValue::as_str).unwrap_or("")
}

fn get_json(port: u16, path: &str) -> JsonValue {
    let resp = http_request(port, "GET", path, &[], &[]).unwrap();
    assert_eq!(resp.status, 200, "GET {path}: {}", resp.body_str());
    resp.json()
}

fn post(port: u16, path: &str, body: &str) -> HttpResp {
    http_request(port, "POST", path, &[("Content-Type", "application/json")], body.as_bytes()).unwrap()
}

/// Identifier of the first added recording.
fn added_id(resp: &HttpResp) -> String {
    assert_eq!(resp.status, 202, "body: {}", resp.body_str());
    let json = resp.json();
    let items = json.get("items").and_then(JsonValue::as_array).unwrap();
    text(&items[0], "id").to_string()
}

fn add_local(port: u16, path: &Path, lang: &str) -> String {
    let path = JsonValue::String(path.to_string_lossy().into_owned()).to_compact_string();
    added_id(&post(port, "/api/jobs/local", &format!("{{\"path\":{path},\"lang\":\"{lang}\"}}")))
}

/// Words from `chunk` events; checks that the pieces follow in order, without repeats or gaps.
fn words_from_chunks(events: &[SseEvent], mut have: u64) -> Vec<String> {
    let mut out = Vec::new();
    for ev in events.iter().filter(|e| e.event == "chunk") {
        assert_eq!(ev.data.get("base").and_then(JsonValue::as_u64), Some(have), "gap or repeat in chunks");
        for run in ev.data.get("runs").and_then(JsonValue::as_array).unwrap() {
            assert!(!text(run, "l").is_empty(), "chunk must carry paragraph language");
            let words = run.get("w").and_then(JsonValue::as_array).unwrap();
            have += words.len() as u64;
            out.extend(words.iter().filter_map(JsonValue::as_str).map(str::to_string));
        }
    }
    out
}

fn words_of(rec: &JsonValue) -> Vec<String> {
    let paras = rec.get("paragraphs").and_then(JsonValue::as_array).unwrap();
    paras
        .iter()
        .flat_map(|p| p.get("words").and_then(JsonValue::as_array).unwrap())
        .map(|w| text(w, "text").to_string())
        .collect()
}

/// A few minutes of continuous speech: the same text in a loop.
fn long_speech(dir: &Path, times: u32) -> PathBuf {
    let one = dir.join("one.wav");
    synthesize_sapi_wav(
        "Microsoft Irina Desktop",
        "Сегодня мы поговорим о том, как устроены базы данных. Каждая таблица хранит строки, а индексы ускоряют поиск. Вопросы можно задавать в любой момент.",
        &one,
    );
    let long = dir.join("long.wav");
    run_ffmpeg(&["-stream_loop", &times.to_string(), "-i", one.to_str().unwrap(), "-c", "copy", long.to_str().unwrap()]);
    long
}

fn percent_encode(s: &str) -> String {
    let mut out = String::new();
    for &b in s.as_bytes() {
        if matches!(
            b,
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~'
        ) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn synthesize_sapi_wav(voice: &str, text: &str, out_wav: &Path) {
    let script = format!(
        concat!(
            "[Console]::InputEncoding = [System.Text.Encoding]::UTF8; ",
            "Add-Type -AssemblyName System.Speech; ",
            "$s = New-Object System.Speech.Synthesis.SpeechSynthesizer; ",
            "try {{ $s.SelectVoice($env:FENEK_TEST_VOICE) }} catch {{}}; ",
            "$s.SetOutputToWaveFile($env:FENEK_TEST_OUT); ",
            "$s.Speak($env:FENEK_TEST_TEXT); ",
            "$s.Dispose()"
        )
    );
    let status = Command::new("powershell.exe")
        .args(["-NoProfile", "-Command", &script])
        .env("FENEK_TEST_VOICE", voice)
        .env("FENEK_TEST_OUT", out_wav)
        .env("FENEK_TEST_TEXT", text)
        .stdin(Stdio::null())
        .status()
        .expect("run powershell SAPI5 TTS");
    assert!(status.success(), "SAPI5 TTS failed for voice {voice}");
    assert!(out_wav.is_file(), "SAPI5 WAV was not created");
}

fn ffmpeg_bin() -> PathBuf {
    resolve_tool("FENEK_FFMPEG", "ffmpeg.exe", Path::new(FALLBACK_FFMPEG))
}

fn run_ffmpeg(args: &[&str]) {
    let out = Command::new(ffmpeg_bin())
        .args(["-nostdin", "-y", "-v", "error"])
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("spawn ffmpeg");
    assert!(
        out.status.success(),
        "ffmpeg failed ({:?}): {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
}

fn generate_8_media_fixtures(dir: &Path) -> (PathBuf, PathBuf, Vec<(&'static str, PathBuf)>) {
    let en_raw = dir.join("en_raw.wav");
    let ru_raw = dir.join("ru_raw.wav");

    synthesize_sapi_wav(
        "Microsoft David Desktop",
        "Hello everyone, welcome to this local speech recognition lecture about deep learning and neural networks.",
        &en_raw,
    );
    synthesize_sapi_wav(
        "Microsoft Irina Desktop",
        "Привет всем, добро пожаловать на лекцию по распознаванию речи и нейронным сетям.",
        &ru_raw,
    );

    let wav_en = dir.join("sample_en.wav");
    let wav_ru = dir.join("лекция_ru.wav");

    run_ffmpeg(&[
        "-i",
        en_raw.to_str().unwrap(),
        "-ar",
        "16000",
        "-ac",
        "1",
        wav_en.to_str().unwrap(),
    ]);
    run_ffmpeg(&[
        "-i",
        ru_raw.to_str().unwrap(),
        "-ar",
        "16000",
        "-ac",
        "1",
        wav_ru.to_str().unwrap(),
    ]);

    let mp3 = dir.join("clip_en.mp3");
    let ogg = dir.join("clip_ru.ogg");
    let m4a = dir.join("clip_en.m4a");
    let mp4 = dir.join("clip_ru.mp4");
    let mkv = dir.join("clip_en.mkv");
    let mov = dir.join("clip_ru.mov");
    let webm = dir.join("clip_en.webm");

    run_ffmpeg(&[
        "-i",
        wav_en.to_str().unwrap(),
        "-c:a",
        "libmp3lame",
        "-q:a",
        "4",
        mp3.to_str().unwrap(),
    ]);
    run_ffmpeg(&[
        "-i",
        wav_ru.to_str().unwrap(),
        "-c:a",
        "libvorbis",
        "-q:a",
        "4",
        ogg.to_str().unwrap(),
    ]);
    run_ffmpeg(&[
        "-i",
        wav_en.to_str().unwrap(),
        "-c:a",
        "aac",
        "-b:a",
        "96k",
        m4a.to_str().unwrap(),
    ]);

    for (audio_in, video_out, vcodec, acodec) in [
        (&wav_ru, &mp4, "libx264", "aac"),
        (&wav_en, &mkv, "libvpx", "libopus"),
        (&wav_ru, &mov, "libx264", "aac"),
        (&wav_en, &webm, "libvpx", "libopus"),
    ] {
        run_ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            "color=c=0x17212b:s=320x240:r=10",
            "-i",
            audio_in.to_str().unwrap(),
            "-shortest",
            "-c:v",
            vcodec,
            "-c:a",
            acodec,
            "-pix_fmt",
            "yuv420p",
            video_out.to_str().unwrap(),
        ]);
    }

    let formats = vec![
        ("ru_mp4", mp4),
        ("en_mkv", mkv),
        ("ru_mov", mov),
        ("en_webm", webm),
        ("en_mp3", mp3),
        ("ru_ogg", ogg),
        ("en_m4a", m4a),
        ("ru_wav", wav_ru.clone()),
    ];
    let _ = fs::remove_file(&en_raw);
    let _ = fs::remove_file(&ru_raw);

    (wav_en, wav_ru, formats)
}

fn collect_transcript_text(rec: &JsonValue) -> String {
    let mut parts = Vec::new();
    if let Some(paras) = rec.get("paragraphs").and_then(JsonValue::as_array) {
        for p in paras {
            if let Some(words) = p.get("words").and_then(JsonValue::as_array) {
                let mut s = String::new();
                for (i, w) in words.iter().enumerate() {
                    let join = w.get("join").and_then(JsonValue::as_bool).unwrap_or(false);
                    if i > 0 && !join {
                        s.push(' ');
                    }
                    if let Some(t) = w.get("text").and_then(JsonValue::as_str) {
                        s.push_str(t);
                    }
                }
                if !s.is_empty() {
                    parts.push(s);
                }
            }
        }
    }
    parts.join("\n\n")
}

fn is_valid_srt_timestamp(ts: &str) -> bool {
    let b = ts.as_bytes();
    b.len() == 12
        && b[0].is_ascii_digit()
        && b[1].is_ascii_digit()
        && b[2] == b':'
        && b[3].is_ascii_digit()
        && b[4].is_ascii_digit()
        && b[5] == b':'
        && b[6].is_ascii_digit()
        && b[7].is_ascii_digit()
        && b[8] == b','
        && b[9].is_ascii_digit()
        && b[10].is_ascii_digit()
        && b[11].is_ascii_digit()
}

#[test]
fn static_assets_health_and_offline_guarantees() {
    let tmp = TempDir::new("fenek_it_static");
    let data_dir = tmp.path().join("data");
    let srv = ServerHandle::spawn(&data_dir);

    let health = http_request(srv.port, "GET", "/api/health", &[], &[]).unwrap();
    assert_eq!(health.status, 200);
    let hj = health.json();
    assert_eq!(hj.get("ok").and_then(JsonValue::as_bool), Some(true));
    assert_eq!(hj.get("ffmpeg").and_then(JsonValue::as_bool), Some(true));
    assert_eq!(hj.get("ffprobe").and_then(JsonValue::as_bool), Some(true));

    for asset in ["/", "/styles.css", "/theme.js", "/lang.js", "/util.js", "/ui.js", "/transcript.js", "/player.js", "/sidebar.js", "/app.js"] {
        let resp = http_request(srv.port, "GET", asset, &[], &[]).unwrap();
        assert_eq!(resp.status, 200, "asset {asset}");
        assert_eq!(resp.header("Cache-Control"), Some("no-store"));
        // The SVG namespace is not a link, nothing is loaded from it.
        let body = resp.body_str().replace("http://www.w3.org/2000/svg", "");
        assert!(
            !body.contains("http://") && !body.contains("https://"),
            "asset {asset} must contain zero external HTTP/HTTPS URLs"
        );
    }

    // A foreign page must neither read nor start anything
    let port = srv.port.to_string();
    let ours = format!("http://127.0.0.1:{port}");
    for (origin, host, status) in [
        (ours.as_str(), None, 200),
        ("https://example.com", None, 403),
        ("null", None, 403),
        (ours.as_str(), Some("evil.example:80"), 403),
    ] {
        let mut headers = vec![("Origin", origin)];
        headers.extend(host.map(|h| ("Host", h)));
        let resp = http_request(srv.port, "GET", "/api/history", &headers, &[]).unwrap();
        assert_eq!(resp.status, status, "origin {origin}, host {host:?}");
    }

    // Validation error checks
    let empty_upload = http_request(
        srv.port,
        "POST",
        "/api/jobs?filename=empty.wav&lang=auto",
        &[("Content-Type", "application/octet-stream")],
        &[],
    )
    .unwrap();
    assert_eq!(empty_upload.status, 400);

    let bad_lang = http_request(
        srv.port,
        "POST",
        "/api/jobs?filename=test.wav&lang=fr",
        &[("Content-Type", "application/octet-stream")],
        b"1234",
    )
    .unwrap();
    assert_eq!(bad_lang.status, 400);

    let missing_local = http_request(
        srv.port,
        "POST",
        "/api/jobs/local",
        &[("Content-Type", "application/json")],
        br#"{"path":"D:\\nonexistent_fenek_12345.wav","lang":"auto"}"#,
    )
    .unwrap();
    assert_eq!(missing_local.status, 404);
}

#[test]
fn eight_media_formats_ru_en_lid_streaming_exports_restart_and_missing_source() {
    let tmp = TempDir::new("fenek_it_e2e");
    let media_dir = tmp.path().join("fixtures");
    let data_dir = tmp.path().join("data");
    fs::create_dir_all(&media_dir).unwrap();

    let (wav_en, _wav_ru, formats) = generate_8_media_fixtures(&media_dir);
    let srv = ServerHandle::spawn(&data_dir);

    // 1. Test all 8 formats across upload (POST /api/jobs) and local (POST /api/jobs/local)
    //    with auto language detection (RU/EN) + manual override checks.
    let mut created_ids: Vec<(String, String, PathBuf)> = Vec::new();

    for (idx, (tag, path)) in formats.iter().enumerate() {
        let is_ru = tag.starts_with("ru");
        let expected_lang = if is_ru { "ru" } else { "en" };
        let fname = path.file_name().unwrap().to_str().unwrap();

        let mut stream = EventStream::open(srv.port);
        let (id, kind) = if idx % 2 == 0 {
            // Mode A: Browser upload streaming
            let bytes = fs::read(path).expect("read media fixture");
            let target = format!(
                "/api/jobs?filename={}&lang=auto",
                percent_encode(fname)
            );
            let resp = http_request(
                srv.port,
                "POST",
                &target,
                &[("Content-Type", "application/octet-stream")],
                &bytes,
            )
            .unwrap();
            assert_eq!(resp.status, 202, "upload {fname} failed: {}", resp.body_str());
            (added_id(&resp), "uploaded".to_string())
        } else {
            // Mode B: Zero-copy local path
            (add_local(srv.port, path, "auto"), "local".to_string())
        };

        let events = stream.until_finished(&id);
        let rec = get_json(srv.port, &format!("/api/history/{id}"));
        let rec = &rec;
        assert_eq!(words_from_chunks(&events, 0), words_of(rec), "live text differs from the saved one: {fname}");
        assert_eq!(rec.get("status").and_then(JsonValue::as_str), Some("done"));
        assert_eq!(
            rec.get("lang").and_then(JsonValue::as_str),
            Some(expected_lang),
            "TinyLID mismatch for {fname}"
        );
        assert!(
            rec.get("lang_prob").and_then(JsonValue::as_f32).is_some(),
            "auto mode should include lang_prob for {fname}"
        );

        let text = collect_transcript_text(rec).to_lowercase();
        if is_ru {
            assert!(
                text.contains("привет") || text.contains("лекц") || text.contains("речи"),
                "unexpected RU transcript for {fname}: {text}"
            );
        } else {
            assert!(
                text.contains("hello") || text.contains("lecture") || text.contains("neural"),
                "unexpected EN transcript for {fname}: {text}"
            );
        }

        created_ids.push((id, kind, path.clone()));
    }

    // 2. Manual language override (explicit lang=en and lang=ru)
    let mut stream = EventStream::open(srv.port);
    let manual_id = add_local(srv.port, &wav_en, "en");
    stream.until_finished(&manual_id);
    let manual_rec = get_json(srv.port, &format!("/api/history/{manual_id}"));
    assert_eq!(manual_rec.get("lang").and_then(JsonValue::as_str), Some("en"));
    assert_eq!(
        manual_rec.get("lang_mode").and_then(JsonValue::as_str),
        Some("en")
    );
    assert!(manual_rec.get("lang_prob").unwrap().is_null());

    // 3. Export .txt and .srt verification
    let (sample_id, _, _) = &created_ids[0];
    let txt_resp = http_request(
        srv.port,
        "GET",
        &format!("/api/history/{sample_id}/export?format=txt"),
        &[],
        &[],
    )
    .unwrap();
    assert_eq!(txt_resp.status, 200);
    assert!(
        txt_resp
            .header("Content-Disposition")
            .unwrap_or("")
            .contains("attachment;")
    );
    assert!(!txt_resp.body_str().trim().is_empty());

    let srt_resp = http_request(
        srv.port,
        "GET",
        &format!("/api/history/{sample_id}/export?format=srt"),
        &[],
        &[],
    )
    .unwrap();
    assert_eq!(srt_resp.status, 200);
    let srt_text = srt_resp.body_str();
    let timing_lines: Vec<&str> = srt_text.lines().filter(|l| l.contains(" --> ")).collect();
    assert!(!timing_lines.is_empty(), "SRT must contain timing lines");
    for line in timing_lines {
        let (a, b) = line.split_once(" --> ").unwrap();
        assert!(is_valid_srt_timestamp(a), "bad SRT start: {a}");
        assert!(is_valid_srt_timestamp(b), "bad SRT end: {b}");
        assert!(a <= b, "SRT timestamps must be monotonic: {line}");
    }

    // 4. Media Range 206, 416, and ?compat=1 fallback on MKV
    let (mkv_id, _, _) = &created_ids[1];
    let range_resp = http_request(
        srv.port,
        "GET",
        &format!("/api/media/{mkv_id}"),
        &[("Range", "bytes=0-63")],
        &[],
    )
    .unwrap();
    assert_eq!(range_resp.status, 206);
    assert_eq!(range_resp.body.len(), 64);
    assert!(
        range_resp
            .header("Content-Range")
            .unwrap_or("")
            .starts_with("bytes 0-63/")
    );

    let bad_range = http_request(
        srv.port,
        "GET",
        &format!("/api/media/{mkv_id}"),
        &[("Range", "bytes=999999999-")],
        &[],
    )
    .unwrap();
    assert_eq!(bad_range.status, 416);

    let compat_resp = http_request(
        srv.port,
        "GET",
        &format!("/api/media/{mkv_id}?compat=1"),
        &[("Range", "bytes=0-15")],
        &[],
    )
    .unwrap();
    assert_eq!(compat_resp.status, 206);
    assert_eq!(compat_resp.header("Content-Type"), Some("video/mp4"));
    assert_eq!(compat_resp.body.len(), 16);

    // 5. Server restart persistence on the same --data-dir
    srv.stop();
    let srv2 = ServerHandle::spawn(&data_dir);

    let hist_resp = http_request(srv2.port, "GET", "/api/history", &[], &[]).unwrap();
    assert_eq!(hist_resp.status, 200);
    let hist_json = hist_resp.json();
    let items = hist_json
        .get("items")
        .and_then(JsonValue::as_array)
        .unwrap();
    assert!(items.len() >= 9, "expected all persisted items after restart");

    let persisted_rec = http_request(
        srv2.port,
        "GET",
        &format!("/api/history/{mkv_id}"),
        &[],
        &[],
    )
    .unwrap();
    assert_eq!(persisted_rec.status, 200);
    let pj = persisted_rec.json();
    assert_eq!(pj.get("source_exists").and_then(JsonValue::as_bool), Some(true));
    assert!(!collect_transcript_text(&pj).is_empty());

    // 6. Missing source file resilience + relink + delete
    let local_wav_id = &created_ids[7].0;
    let local_wav_path = &created_ids[7].2;
    fs::remove_file(local_wav_path).expect("remove local wav fixture");

    let missing_hist = http_request(
        srv2.port,
        "GET",
        &format!("/api/history/{local_wav_id}"),
        &[],
        &[],
    )
    .unwrap();
    assert_eq!(missing_hist.status, 200);
    let mj = missing_hist.json();
    assert_eq!(mj.get("source_exists").and_then(JsonValue::as_bool), Some(false));
    assert!(!collect_transcript_text(&mj).is_empty());

    let missing_media = http_request(
        srv2.port,
        "GET",
        &format!("/api/media/{local_wav_id}"),
        &[],
        &[],
    )
    .unwrap();
    assert_eq!(missing_media.status, 404);
    assert_eq!(
        missing_media.json().get("error").and_then(JsonValue::as_str),
        Some("source_missing")
    );

    // Export still succeeds even when source file is deleted
    let missing_srt = http_request(
        srv2.port,
        "GET",
        &format!("/api/history/{local_wav_id}/export?format=srt"),
        &[],
        &[],
    )
    .unwrap();
    assert_eq!(missing_srt.status, 200);
    assert!(missing_srt.body_str().contains(" --> "));

    // Relink via PATCH
    let relink_body = JsonValue::Object(vec![(
        "source_path".to_string(),
        JsonValue::String(wav_en.to_string_lossy().into_owned()),
    )])
    .to_compact_string();
    let relink_resp = http_request(
        srv2.port,
        "PATCH",
        &format!("/api/history/{local_wav_id}"),
        &[("Content-Type", "application/json")],
        relink_body.as_bytes(),
    )
    .unwrap();
    assert_eq!(relink_resp.status, 200);
    assert_eq!(
        relink_resp.json().get("source_exists").and_then(JsonValue::as_bool),
        Some(true)
    );

    // Delete local record -> local wav_en must NOT be deleted on disk
    let del_local = http_request(
        srv2.port,
        "DELETE",
        &format!("/api/history/{local_wav_id}"),
        &[],
        &[],
    )
    .unwrap();
    assert_eq!(del_local.status, 200);
    assert!(wav_en.is_file(), "deleting local history must never delete user file");

    // Delete uploaded record -> uploaded media copy in data/media/ MUST be cleaned up
    let uploaded_id = &created_ids[0].0;
    let uploaded_rec = http_request(
        srv2.port,
        "GET",
        &format!("/api/history/{uploaded_id}"),
        &[],
        &[],
    )
    .unwrap()
    .json();
    let uploaded_copy = PathBuf::from(uploaded_rec.get("source_path").and_then(JsonValue::as_str).unwrap());
    assert!(uploaded_copy.is_file());
    let del_uploaded = http_request(
        srv2.port,
        "DELETE",
        &format!("/api/history/{uploaded_id}"),
        &[],
        &[],
    )
    .unwrap();
    assert_eq!(del_uploaded.status, 200);
    assert!(!uploaded_copy.is_file(), "deleting uploaded record must remove managed copy");
    let after_del = http_request(
        srv2.port,
        "GET",
        &format!("/api/history/{uploaded_id}"),
        &[],
        &[],
    )
    .unwrap();
    assert_eq!(after_del.status, 404);

    // 7. Corrupt media handling leaves server healthy
    let mut stream = EventStream::open(srv2.port);
    let corrupt_resp = http_request(
        srv2.port,
        "POST",
        "/api/jobs?filename=corrupt.mp4&lang=auto",
        &[("Content-Type", "application/octet-stream")],
        b"not a real mp4 file",
    )
    .unwrap();
    let corrupt = stream.until_finished(&added_id(&corrupt_resp));
    let item = &corrupt.last().unwrap().data;
    assert_eq!(text(item, "status"), "error");
    assert!(!text(item, "error").is_empty());
    let health_after = http_request(srv2.port, "GET", "/api/health", &[], &[]).unwrap();
    assert_eq!(health_after.status, 200);

    // 8. Job cancellation
    let long_wav = media_dir.join("long_cancel.wav");
    run_ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=440:duration=20",
        "-ar",
        "16000",
        "-ac",
        "1",
        long_wav.to_str().unwrap(),
    ]);
    let long_id = add_local(srv2.port, &long_wav, "en");
    thread::sleep(Duration::from_millis(120));
    assert_eq!(post(srv2.port, &format!("/api/jobs/{long_id}/cancel"), "").status, 200);
    let last = stream.until_finished(&long_id).pop().unwrap();
    assert!(matches!(text(&last.data, "status"), "cancelled" | "done"), "{last:?}");
}

#[test]
fn mixed_ru_en_transcription_switches_languages_and_persists_badges() {
    let media_tmp = TempDir::new("fenek_mixed_media");
    let data_tmp = TempDir::new("fenek_mixed_data");

    let ru_raw = media_tmp.path().join("part_ru.wav");
    let en_raw = media_tmp.path().join("part_en.wav");
    let mixed_wav = media_tmp.path().join("mixed_ru_en.wav");

    synthesize_sapi_wav(
        "Microsoft Irina Desktop",
        "Привет всем, добро пожаловать на нашу лекцию по программированию и алгоритмам.",
        &ru_raw,
    );
    synthesize_sapi_wav(
        "Microsoft David Desktop",
        "Hello everyone, welcome to this English segment about deep learning and neural networks.",
        &en_raw,
    );

    run_ffmpeg(&[
        "-i",
        ru_raw.to_str().unwrap(),
        "-f",
        "lavfi",
        "-t",
        "1.0",
        "-i",
        "anullsrc=r=16000:cl=mono",
        "-i",
        en_raw.to_str().unwrap(),
        "-filter_complex",
        "[0:a]aresample=16000,aformat=channel_layouts=mono[a0];[2:a]aresample=16000,aformat=channel_layouts=mono[a2];[a0][1:a][a2]concat=n=3:v=0:a=1[out]",
        "-map",
        "[out]",
        "-ar",
        "16000",
        "-ac",
        "1",
        mixed_wav.to_str().unwrap(),
    ]);

    let srv = ServerHandle::spawn(data_tmp.path());

    let mut stream = EventStream::open(srv.port);
    let id = add_local(srv.port, &mixed_wav, "auto");
    stream.until_finished(&id);
    let rec = get_json(srv.port, &format!("/api/history/{id}"));
    assert_eq!(rec.get("lang_mode").and_then(JsonValue::as_str), Some("auto"));
    assert_eq!(rec.get("lang").and_then(JsonValue::as_str), Some("ru+en"));

    let paras = rec
        .get("paragraphs")
        .and_then(JsonValue::as_array)
        .expect("paragraphs array");
    assert!(paras.len() >= 2, "expected at least 2 paragraphs (RU and EN), got: {paras:?}");

    let ru_para = paras
        .iter()
        .find(|p| p.get("lang").and_then(JsonValue::as_str) == Some("ru"))
        .expect("expected RU paragraph");
    let en_para = paras
        .iter()
        .find(|p| p.get("lang").and_then(JsonValue::as_str) == Some("en"))
        .expect("expected EN paragraph");

    let ru_end = ru_para.get("end").and_then(JsonValue::as_f32).unwrap();
    let en_start = en_para.get("start").and_then(JsonValue::as_f32).unwrap();
    assert!(
        en_start > ru_end,
        "expected EN paragraph start ({en_start}) > RU paragraph end ({ru_end})"
    );

    let extract_text = |p: &JsonValue| -> String {
        p.get("words")
            .and_then(JsonValue::as_array)
            .unwrap()
            .iter()
            .filter_map(|w| w.get("text").and_then(JsonValue::as_str))
            .collect::<Vec<_>>()
            .join(" ")
    };
    let ru_text = extract_text(ru_para);
    let en_text = extract_text(en_para);
    assert!(
        ru_text.chars().any(|c| ('а'..='я').contains(&c) || ('А'..='Я').contains(&c)),
        "expected Cyrillic in RU paragraph, got: {ru_text:?}"
    );
    assert!(
        en_text.chars().any(|c| c.is_ascii_alphabetic()),
        "expected Latin in EN paragraph, got: {en_text:?}"
    );

    // Check SRT export works cleanly on mixed paragraphs
    let srt_resp = http_request(
        srv.port,
        "GET",
        &format!("/api/history/{id}/export?format=srt"),
        &[],
        &[],
    )
    .unwrap();
    assert_eq!(srt_resp.status, 200);
    assert!(srt_resp.body_str().contains("-->"));

    // Verify paragraph lang badges survive server restart
    srv.stop();
    let srv2 = ServerHandle::spawn(data_tmp.path());
    let reloaded = http_request(srv2.port, "GET", &format!("/api/history/{id}"), &[], &[])
        .unwrap()
        .json();
    assert_eq!(reloaded.get("lang").and_then(JsonValue::as_str), Some("ru+en"));
    let reloaded_paras = reloaded
        .get("paragraphs")
        .and_then(JsonValue::as_array)
        .unwrap();
    assert!(reloaded_paras.iter().any(|p| p.get("lang").and_then(JsonValue::as_str) == Some("ru")));
    assert!(reloaded_paras.iter().any(|p| p.get("lang").and_then(JsonValue::as_str) == Some("en")));
}

#[test]
fn stopped_work_continues_without_losing_or_repeating_words() {
    let tmp = TempDir::new("fenek_it_resume");
    let data_dir = tmp.path().join("data");
    let long = long_speech(tmp.path(), 60);
    let srv = ServerHandle::spawn(&data_dir);
    let count = |port: u16, id: &str| get_json(port, &format!("/api/history/{id}")).get("word_count").and_then(JsonValue::as_u64).unwrap();

    // The reference: the whole recording without stops
    let mut stream = EventStream::open(srv.port);
    let whole = add_local(srv.port, &long, "ru");
    stream.until_finished(&whole);
    let expected = count(srv.port, &whole);
    assert!(expected > 500, "only {expected} words");

    // Stopped by the person, then "Continue"
    let id = add_local(srv.port, &long, "ru");
    while !(stream.next().event == "chunk") {}
    post(srv.port, &format!("/api/jobs/{id}/cancel"), "");
    let last = stream.until_finished(&id).pop().unwrap();
    assert_eq!(text(&last.data, "status"), "cancelled");
    let part = count(srv.port, &id);
    assert!(part > 0 && part < expected, "{part} of {expected}");

    assert_eq!(post(srv.port, &format!("/api/jobs/{id}/resume"), "").status, 202);
    assert_eq!(post(srv.port, &format!("/api/jobs/{id}/resume"), "").status, 409);
    let events = stream.until_finished(&id);
    let tail = words_from_chunks(&events, part);
    assert_eq!(text(&events.last().unwrap().data, "status"), "done");
    let total = part + tail.len() as u64;
    assert_eq!(total, count(srv.port, &id));
    // At the joint the model sees a slightly different piece of sound, so a couple of words may differ.
    assert!(total.abs_diff(expected) <= expected / 50, "{total} words instead of {expected}");

    // The program was closed in the middle of work: after a restart it continues by itself
    let killed = add_local(srv.port, &long, "ru");
    while !(stream.next().event == "chunk") {}
    drop(stream);
    srv.stop();
    let srv = ServerHandle::spawn(&data_dir);
    let start = Instant::now();
    loop {
        let rec = get_json(srv.port, &format!("/api/history/{killed}"));
        if text(&rec, "status") == "done" {
            break;
        }
        assert!(matches!(text(&rec, "status"), "queued" | "processing"), "{}", text(&rec, "status"));
        assert!(start.elapsed() < Duration::from_secs(90), "did not finish after restart");
        thread::sleep(Duration::from_millis(200));
    }
    let total = count(srv.port, &killed);
    assert!(total.abs_diff(expected) <= expected / 50, "{total} words instead of {expected}");
}

#[test]
fn restart_search_rename_and_folders() {
    let tmp = TempDir::new("fenek_it_misc");
    let folder = tmp.path().join("папка");
    fs::create_dir_all(&folder).unwrap();
    synthesize_sapi_wav("Microsoft Irina Desktop", "Каждая таблица хранит строки, а индексы ускоряют поиск.", &folder.join("а.wav"));
    synthesize_sapi_wav("Microsoft David Desktop", "Every table stores rows, and an index makes the search faster.", &folder.join("б.wav"));
    fs::write(folder.join("заметки.docx"), b"x").unwrap();

    let srv = ServerHandle::spawn(&tmp.path().join("data"));
    let mut stream = EventStream::open(srv.port);
    let path = JsonValue::String(folder.to_string_lossy().into_owned()).to_compact_string();
    let resp = post(srv.port, "/api/jobs/local", &format!("{{\"paths\":[{path}]}}"));
    let json = resp.json();
    let ids: Vec<&str> = json.get("items").and_then(JsonValue::as_array).unwrap().iter().map(|i| text(i, "id")).collect();
    assert_eq!(ids.len(), 2, "only media files from the folder");
    for id in &ids {
        stream.until_finished(id);
    }

    let found = get_json(srv.port, &format!("/api/search?q={}", percent_encode("ТАБЛИЦА хранит")));
    let items = found.get("items").and_then(JsonValue::as_array).unwrap();
    assert_eq!(items.len(), 1, "{found:?}");
    assert_eq!(text(&items[0], "id"), ids[0]);
    assert_eq!(text(&items[0], "found").to_lowercase(), "таблица хранит");

    // Another language at the person's request
    assert_eq!(post(srv.port, &format!("/api/jobs/{}/restart", ids[1]), "{\"lang\":\"fr\"}").status, 400);
    assert_eq!(post(srv.port, &format!("/api/jobs/{}/restart", ids[1]), "{\"lang\":\"en\"}").status, 202);
    let last = stream.until_finished(ids[1]).pop().unwrap();
    assert_eq!((text(&last.data, "status"), text(&last.data, "lang_mode")), ("done", "en"));

    let renamed = http_request(
        srv.port,
        "PATCH",
        &format!("/api/history/{}", ids[0]),
        &[("Content-Type", "application/json")],
        "{\"title\":\"Лекция 1. Базы данных\"}".as_bytes(),
    )
    .unwrap();
    assert_eq!(text(&renamed.json(), "title"), "Лекция 1. Базы данных");
    let export = http_request(srv.port, "GET", &format!("/api/history/{}/export?format=vtt", ids[0]), &[], &[]).unwrap();
    assert!(export.body_str().starts_with("WEBVTT"));
    assert!(export.header("Content-Disposition").unwrap().contains(&percent_encode("Лекция 1. Базы данных.vtt")));

    http_request(srv.port, "DELETE", &format!("/api/history/{}", ids[0]), &[], &[]).unwrap();
    while stream.next().event != "removed" {}
    let left = get_json(srv.port, "/api/history");
    assert_eq!(left.get("items").and_then(JsonValue::as_array).unwrap().len(), 1);
}
