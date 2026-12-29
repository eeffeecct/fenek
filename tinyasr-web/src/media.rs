use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::{Arc, Mutex};

use crate::config::{Config, normalize_path};
use crate::http::{STREAM_CHUNK_BYTES, is_benign_disconnect};
use crate::platform;

pub fn mime_type_for_path(path: &Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase());
    match ext.as_deref() {
        Some("mp4" | "m4v") => "video/mp4",
        Some("mkv") => "video/x-matroska",
        Some("mov") => "video/quicktime",
        Some("webm") => "video/webm",
        Some("avi") => "video/x-msvideo",
        Some("mp3") => "audio/mpeg",
        Some("ogg" | "oga") => "audio/ogg",
        Some("opus") => "audio/opus",
        Some("m4a") => "audio/mp4",
        Some("wav") => "audio/wav",
        Some("flac") => "audio/flac",
        Some("aac") => "audio/aac",
        Some("html" | "htm") => "text/html; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("js" | "mjs") => "application/javascript; charset=utf-8",
        Some("json") => "application/json; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("txt") => "text/plain; charset=utf-8",
        Some("srt") => "application/x-subrip; charset=utf-8",
        _ => "application/octet-stream",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ByteRange {
    pub start: u64,
    pub end: u64,
}

impl ByteRange {
    pub fn len(&self) -> u64 {
        self.end - self.start + 1
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RangeError {
    Invalid,
    Unsatisfiable,
}

/// Parses an HTTP `Range` header (`bytes=0-1023`, `bytes=1000-`, `bytes=-512`).
pub fn parse_range_header(header: &str, total_len: u64) -> Result<ByteRange, RangeError> {
    if total_len == 0 {
        return Err(RangeError::Unsatisfiable);
    }
    let trimmed = header.trim();
    let spec = if trimmed.len() >= 6 && trimmed[..6].eq_ignore_ascii_case("bytes=") {
        trimmed[6..].trim()
    } else {
        return Err(RangeError::Invalid);
    };
    if spec.is_empty() || spec.contains(',') {
        return Err(RangeError::Invalid);
    }
    let (start_str, end_str) = spec.split_once('-').ok_or(RangeError::Invalid)?;
    let start_str = start_str.trim();
    let end_str = end_str.trim();

    if start_str.is_empty() {
        // Suffix byte range: bytes=-N
        if end_str.is_empty() {
            return Err(RangeError::Invalid);
        }
        let suffix = end_str.parse::<u64>().map_err(|_| RangeError::Invalid)?;
        if suffix == 0 {
            return Err(RangeError::Unsatisfiable);
        }
        let start = total_len.saturating_sub(suffix);
        Ok(ByteRange {
            start,
            end: total_len - 1,
        })
    } else if end_str.is_empty() {
        // Open-ended byte range: bytes=S-
        let start = start_str.parse::<u64>().map_err(|_| RangeError::Invalid)?;
        if start >= total_len {
            return Err(RangeError::Unsatisfiable);
        }
        Ok(ByteRange {
            start,
            end: total_len - 1,
        })
    } else {
        // Closed byte range: bytes=S-E
        let start = start_str.parse::<u64>().map_err(|_| RangeError::Invalid)?;
        let end = end_str.parse::<u64>().map_err(|_| RangeError::Invalid)?;
        if start > end || start >= total_len {
            return Err(RangeError::Unsatisfiable);
        }
        Ok(ByteRange {
            start,
            end: end.min(total_len - 1),
        })
    }
}

/// Streams a local file over `stream`, supporting HTTP `Range` (`206 Partial Content`, `416`).
/// Benign socket disconnects (`BrokenPipe`, `ConnectionReset`, `ConnectionAborted`) return `Ok(())`.
pub fn serve_file_with_range(
    stream: &mut TcpStream,
    path: &Path,
    range_header: Option<&str>,
    content_type: &str,
    head_only: bool,
) -> io::Result<()> {
    let mut file = File::open(path)?;
    let total_len = file.metadata()?.len();

    let (status, reason, range_opt, extra_headers) = match range_header {
        Some(hdr) => match parse_range_header(hdr, total_len) {
            Ok(r) => (
                206u16,
                "Partial Content",
                Some(r),
                format!(
                    "Content-Range: bytes {}-{}/{}\r\nContent-Length: {}\r\n",
                    r.start,
                    r.end,
                    total_len,
                    r.len()
                ),
            ),
            Err(_) => {
                let head = format!(
                    "HTTP/1.1 416 Range Not Satisfiable\r\nAccept-Ranges: bytes\r\nContent-Range: bytes */{total_len}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                return write_ignoring_disconnect(stream, head.as_bytes());
            }
        },
        None => (
            200u16,
            "OK",
            None,
            format!("Content-Length: {total_len}\r\n"),
        ),
    };

    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nAccept-Ranges: bytes\r\nCache-Control: no-store\r\n{extra_headers}Connection: close\r\n\r\n"
    );

    if let Err(e) = stream.write_all(head.as_bytes()) {
        if is_benign_disconnect(&e) {
            return Ok(());
        }
        return Err(e);
    }

    if head_only {
        let _ = stream.flush();
        return Ok(());
    }

    let mut remaining = match range_opt {
        Some(r) => {
            file.seek(SeekFrom::Start(r.start))?;
            r.len()
        }
        None => total_len,
    };

    let mut buf = vec![0u8; STREAM_CHUNK_BYTES];
    while remaining > 0 {
        let want = (remaining as usize).min(buf.len());
        let n = file.read(&mut buf[..want])?;
        if n == 0 {
            break;
        }
        match stream.write_all(&buf[..n]) {
            Ok(()) => {
                remaining -= n as u64;
            }
            Err(e) if is_benign_disconnect(&e) => return Ok(()),
            Err(e) => return Err(e),
        }
    }

    match stream.flush() {
        Ok(()) => Ok(()),
        Err(e) if is_benign_disconnect(&e) => Ok(()),
        Err(e) => Err(e),
    }
}

fn write_ignoring_disconnect(stream: &mut TcpStream, bytes: &[u8]) -> io::Result<()> {
    match stream.write_all(bytes).and_then(|()| stream.flush()) {
        Ok(()) => Ok(()),
        Err(e) if is_benign_disconnect(&e) => Ok(()),
        Err(e) => Err(e),
    }
}

/// RAII guard ensuring an `ffmpeg` child process is killed and reaped on drop.
pub struct ChildGuard {
    child: Option<Child>,
}

impl ChildGuard {
    pub fn new(child: Child) -> Self {
        Self { child: Some(child) }
    }

    pub fn wait(&mut self) -> io::Result<std::process::ExitStatus> {
        let mut child = self
            .child
            .take()
            .ok_or_else(|| io::Error::other("child already waited"))?;
        child.wait()
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Picture for the list: side of the square in pixels.
const THUMB_SIZE: u32 = 144;
/// Longer video is not transcoded: waiting would take longer than watching.
const MAX_VIDEO_ENCODE_SECS: f32 = 15.0 * 60.0;

/// Files that are prepared once and kept next to the history: pictures for the list and copies for the player.
#[derive(Default)]
pub struct MediaCache {
    locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
}

impl MediaCache {
    /// Two identical requests must not prepare the same file twice.
    fn lock_for(&self, key: &str) -> Arc<Mutex<()>> {
        let mut map = self.locks.lock().unwrap_or_else(|e| e.into_inner());
        map.entry(key.to_string()).or_default().clone()
    }

    fn prepare(
        &self,
        cache_dir: &Path,
        name: &str,
        make: impl FnOnce(&Path) -> Result<(), String>,
    ) -> Result<PathBuf, String> {
        let lock = self.lock_for(name);
        let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        let target = normalize_path(&cache_dir.join(name));
        if target.metadata().is_ok_and(|m| m.len() > 0) {
            return Ok(target);
        }
        fs::create_dir_all(cache_dir).map_err(|e| format!("could not create the cache folder: {e}"))?;
        // The extension stays last: ffmpeg picks the format by it.
        let tmp = target.with_file_name(format!("tmp_{name}"));
        let made = make(&tmp).and_then(|()| {
            fs::rename(&tmp, &target).map_err(|e| format!("could not save the file to the cache: {e}"))
        });
        if let Err(e) = made {
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
        Ok(target)
    }

    pub fn thumbnail(&self, cfg: &Config, cache_dir: &Path, id: &str, source: &Path, duration: Option<f32>) -> Result<PathBuf, String> {
        self.prepare(cache_dir, &format!("{id}_thumb.jpg"), |out| {
            // The first seconds are often black.
            let at = duration.map_or(1.0, |d| (d * 0.1).min(60.0));
            let filter = format!(
                "scale={THUMB_SIZE}:{THUMB_SIZE}:force_original_aspect_ratio=increase,crop={THUMB_SIZE}:{THUMB_SIZE}"
            );
            run_ffmpeg(
                &cfg.ffmpeg_bin,
                &["-ss", &format!("{at:.2}")],
                source,
                &["-an", "-frames:v", "1", "-vf", &filter, "-q:v", "4", "-f", "mjpeg"],
                out,
            )
        })
    }

    /// A copy the browser engine will definitely play. Whatever can be is carried over without transcoding.
    pub fn compat(
        &self,
        cfg: &Config,
        cache_dir: &Path,
        id: &str,
        source: &Path,
        media_type: &str,
        duration: Option<f32>,
    ) -> Result<PathBuf, String> {
        self.prepare(cache_dir, &format!("{id}_compat.mp4"), |out| {
            let audio_codec = probe_codec(&cfg.ffprobe_bin, source, "a:0");
            let audio: &[&str] = match audio_codec.as_deref() {
                Some("aac" | "mp3") => &["-c:a", "copy"],
                _ => &["-c:a", "aac", "-b:a", "160k"],
            };
            let finish = ["-sn", "-dn", "-movflags", "+faststart", "-f", "mp4"];
            let try_with = |video: &[&str]| run_ffmpeg(&cfg.ffmpeg_bin, &[], source, &[video, audio, &finish].concat(), out);

            if media_type == "video" {
                let codec = probe_codec(&cfg.ffprobe_bin, source, "v:0");
                if codec.as_deref() == Some("h264") && try_with(&["-c:v", "copy"]).is_ok() {
                    return Ok(());
                }
                if duration.is_none_or(|d| d <= MAX_VIDEO_ENCODE_SECS)
                    && try_with(&["-c:v", "libx264", "-preset", "ultrafast", "-crf", "24", "-pix_fmt", "yuv420p", "-vf", "scale='min(1280,iw)':-2"]).is_ok()
                {
                    return Ok(());
                }
            }
            try_with(&["-vn"])
        })
    }
}

fn probe_codec(ffprobe_bin: &Path, source: &Path, stream: &str) -> Option<String> {
    let out = platform::command(ffprobe_bin)
        .args(["-v", "error", "-select_streams", stream, "-show_entries", "stream=codec_name"])
        .args(["-of", "default=noprint_wrappers=1:nokey=1", "-i"])
        .arg(source)
        .stdin(Stdio::null())
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    text.lines().next().map(|l| l.trim().to_ascii_lowercase()).filter(|l| !l.is_empty())
}

const STDERR_CAP: usize = 16 * 1024;

fn run_ffmpeg(bin: &Path, before: &[&str], source: &Path, after: &[&str], dest: &Path) -> Result<(), String> {
    let child = platform::command(bin)
        .args(["-nostdin", "-y", "-v", "error"])
        .args(before)
        .arg("-i")
        .arg(source)
        .args(after)
        .arg(dest)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("could not start ffmpeg: {e}"))?;

    let (status, stderr) = wait_with_bounded_stderr(child, STDERR_CAP)?;
    if status.success() {
        Ok(())
    } else if stderr.is_empty() {
        Err(format!("ffmpeg exited with code {status}"))
    } else {
        Err(stderr)
    }
}

fn wait_with_bounded_stderr(
    mut child: Child,
    max_bytes: usize,
) -> Result<(std::process::ExitStatus, String), String> {
    let stderr_pipe = child.stderr.take();
    let stderr_handle = std::thread::spawn(move || -> Vec<u8> {
        let mut collected = Vec::new();
        if let Some(mut pipe) = stderr_pipe {
            let mut buf = [0u8; 4096];
            loop {
                match pipe.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if collected.len() < max_bytes {
                            let take = (max_bytes - collected.len()).min(n);
                            collected.extend_from_slice(&buf[..take]);
                        }
                    }
                }
            }
        }
        collected
    });

    let mut guard = ChildGuard::new(child);
    let wait_res = guard
        .wait()
        .map_err(|e| format!("failed waiting for ffmpeg: {e}"));
    let stderr_bytes = stderr_handle.join().unwrap_or_default();
    let status = wait_res?;
    let stderr_text = String::from_utf8_lossy(&stderr_bytes).trim().to_string();
    Ok((status, stderr_text))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::thread;

    #[test]
    fn mime_types_cover_expected_media() {
        assert_eq!(mime_type_for_path(Path::new("a.mp4")), "video/mp4");
        assert_eq!(mime_type_for_path(Path::new("a.MKV")), "video/x-matroska");
        assert_eq!(mime_type_for_path(Path::new("a.mov")), "video/quicktime");
        assert_eq!(mime_type_for_path(Path::new("a.webm")), "video/webm");
        assert_eq!(mime_type_for_path(Path::new("a.mp3")), "audio/mpeg");
        assert_eq!(mime_type_for_path(Path::new("a.ogg")), "audio/ogg");
        assert_eq!(mime_type_for_path(Path::new("a.m4a")), "audio/mp4");
        assert_eq!(mime_type_for_path(Path::new("a.wav")), "audio/wav");
        assert_eq!(mime_type_for_path(Path::new("a.flac")), "audio/flac");
        assert_eq!(mime_type_for_path(Path::new("a.aac")), "audio/aac");
        assert_eq!(mime_type_for_path(Path::new("a.opus")), "audio/opus");
        assert_eq!(mime_type_for_path(Path::new("a.avi")), "video/x-msvideo");
    }

    #[test]
    fn range_parsing_closed_open_suffix_and_416() {
        assert_eq!(
            parse_range_header("bytes=0-1023", 5000),
            Ok(ByteRange { start: 0, end: 1023 })
        );
        assert_eq!(
            parse_range_header("bytes=1000-", 5000),
            Ok(ByteRange { start: 1000, end: 4999 })
        );
        assert_eq!(
            parse_range_header("bytes=-512", 5000),
            Ok(ByteRange { start: 4488, end: 4999 })
        );
        assert_eq!(
            parse_range_header("bytes=-9000", 500),
            Ok(ByteRange { start: 0, end: 499 })
        );
        assert_eq!(
            parse_range_header("bytes=100-99999", 500),
            Ok(ByteRange { start: 100, end: 499 })
        );

        assert!(parse_range_header("bytes=5000-", 5000).is_err());
        assert!(parse_range_header("bytes=500-100", 5000).is_err());
        assert!(parse_range_header("bytes=-0", 5000).is_err());
        assert!(parse_range_header("items=0-10", 5000).is_err());
        assert!(parse_range_header("bytes=0-1,2-3", 5000).is_err());
        assert!(parse_range_header("bytes=0-0", 0).is_err());
    }

    #[test]
    fn serve_file_streams_206_and_416() {
        let tmp = std::env::temp_dir().join(format!("tinyasr_tool_media_test_{}.bin", std::process::id()));
        fs::write(&tmp, b"0123456789ABCDEF").expect("write temp file");

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let tmp_clone = tmp.clone();

        let srv = thread::spawn(move || {
            for _ in 0..2 {
                let (mut s, _) = listener.accept().expect("accept");
                let mut req_buf = [0u8; 256];
                let n = s.read(&mut req_buf).expect("read");
                let req = String::from_utf8_lossy(&req_buf[..n]);
                if req.contains("valid") {
                    serve_file_with_range(
                        &mut s,
                        &tmp_clone,
                        Some("bytes=4-9"),
                        "application/octet-stream",
                        false,
                    )
                    .expect("serve 206");
                } else {
                    serve_file_with_range(
                        &mut s,
                        &tmp_clone,
                        Some("bytes=100-200"),
                        "application/octet-stream",
                        false,
                    )
                    .expect("serve 416");
                }
            }
        });

        let mut c1 = TcpStream::connect(addr).expect("connect 1");
        c1.write_all(b"valid").unwrap();
        let mut r1 = String::new();
        c1.read_to_string(&mut r1).unwrap();
        assert!(r1.starts_with("HTTP/1.1 206 Partial Content"));
        assert!(r1.contains("Content-Range: bytes 4-9/16"));
        assert!(r1.ends_with("\r\n\r\n456789"));

        let mut c2 = TcpStream::connect(addr).expect("connect 2");
        c2.write_all(b"bad").unwrap();
        let mut r2 = String::new();
        c2.read_to_string(&mut r2).unwrap();
        assert!(r2.starts_with("HTTP/1.1 416 Range Not Satisfiable"));
        assert!(r2.contains("Content-Range: bytes */16"));

        srv.join().expect("join");
        let _ = fs::remove_file(&tmp);
    }

    #[test]
    fn bounded_stderr_drains_large_output_without_deadlock() {
        let child = std::process::Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-Command",
                "[Console]::Error.Write(('X' * 32768)); exit 2",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn powershell");

        let (status, stderr) =
            wait_with_bounded_stderr(child, STDERR_CAP).expect("wait child");
        assert!(!status.success());
        assert_eq!(stderr.len(), STDERR_CAP);
        assert!(stderr.bytes().all(|b| b == b'X'));
    }
}
