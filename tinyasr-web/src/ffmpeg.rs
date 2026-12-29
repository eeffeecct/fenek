use std::io::{self, Read};
use std::path::Path;
use std::process::{Child, ChildStdout, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use crate::config::{Config, normalize_path};
use crate::platform::command;

pub const SAMPLE_RATE: u32 = 16_000;
pub const DEFAULT_CHUNK_SAMPLES: usize = 8_192;
const STDERR_CAP_BYTES: usize = 16 * 1024;

#[derive(Debug, Clone, PartialEq)]
pub struct MediaProbe {
    pub duration_secs: Option<f32>,
    pub media_type: String,
    pub has_audio: bool,
}

pub fn probe_media(cfg: &Config, path: &Path) -> Result<MediaProbe, String> {
    let norm = normalize_path(path);
    if !norm.is_file() {
        return Err(format!("media file not found: {}", norm.display()));
    }

    let out = command(&cfg.ffprobe_bin)
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-show_entries",
            "stream=codec_type:stream_disposition=attached_pic",
            "-of",
            "default=noprint_wrappers=1",
            "-i",
        ])
        .arg(&norm)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("failed to run ffprobe: {e}"))?;

    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if stderr.is_empty() {
            format!("ffprobe exited with status {}", out.status)
        } else {
            format!("ffprobe error: {stderr}")
        });
    }

    let stdout = String::from_utf8_lossy(&out.stdout);
    Ok(parse_ffprobe_output(&stdout))
}

pub fn parse_ffprobe_output(stdout: &str) -> MediaProbe {
    let mut duration_secs: Option<f32> = None;
    let (mut videos, mut covers) = (0, 0);
    let mut has_audio = false;

    for raw_line in stdout.lines() {
        let line = raw_line.trim();
        if let Some(val) = line.strip_prefix("duration=") {
            let v = val.trim();
            if !v.eq_ignore_ascii_case("N/A")
                && let Ok(parsed) = v.parse::<f32>()
                && parsed.is_finite()
                && parsed > 0.0
            {
                duration_secs = Some(parsed);
            }
        } else if let Some(val) = line.strip_prefix("codec_type=") {
            match val.trim() {
                "video" => videos += 1,
                "audio" => has_audio = true,
                _ => {}
            }
        } else if line == "DISPOSITION:attached_pic=1" {
            covers += 1;
        }
    }
    // Album art in an mp3 is "video" too, but there is nothing to watch.
    let has_video = videos > covers;

    MediaProbe {
        duration_secs,
        media_type: if has_video {
            "video".to_string()
        } else {
            "audio".to_string()
        },
        has_audio,
    }
}

#[derive(Clone)]
pub struct PcmKillHandle {
    child: Arc<Mutex<Option<Child>>>,
    killed: Arc<AtomicBool>,
}

impl PcmKillHandle {
    pub fn kill(&self) {
        self.killed.store(true, Ordering::SeqCst);
        if let Ok(mut guard) = self.child.lock()
            && let Some(ref mut ch) = *guard
        {
            let _ = ch.kill();
        }
    }

    pub fn was_killed(&self) -> bool {
        self.killed.load(Ordering::SeqCst)
    }
}

pub struct PcmDecoder {
    child: Arc<Mutex<Option<Child>>>,
    killed: Arc<AtomicBool>,
    stdout: Option<ChildStdout>,
    stderr_thread: Option<JoinHandle<String>>,
    tail: [u8; 4],
    tail_len: usize,
    eof: bool,
    finished: bool,
}

impl PcmDecoder {
    /// Decodes the file starting at second `from_secs`.
    pub fn spawn(cfg: &Config, path: &Path, from_secs: f32) -> Result<Self, String> {
        let norm = normalize_path(path);
        if !norm.is_file() {
            return Err(format!("media file not found: {}", norm.display()));
        }

        let mut cmd = command(&cfg.ffmpeg_bin);
        cmd.args(["-nostdin", "-v", "error"]);
        if from_secs > 0.0 {
            cmd.args(["-ss", &format!("{from_secs:.3}")]);
        }
        let mut child = cmd
            .arg("-i")
            .arg(&norm)
            .args([
                "-vn",
                "-sn",
                "-dn",
                "-ac",
                "1",
                "-ar",
                "16000",
                "-f",
                "f32le",
                "pipe:1",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("failed to spawn ffmpeg: {e}"))?;

        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "ffmpeg stdout pipe missing".to_string())?;
        let stderr = child.stderr.take();

        let stderr_thread = Some(thread::spawn(move || {
            let mut collected = Vec::new();
            if let Some(mut err_pipe) = stderr {
                let mut buf = [0u8; 2048];
                loop {
                    match err_pipe.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            if collected.len() < STDERR_CAP_BYTES {
                                let take = n.min(STDERR_CAP_BYTES - collected.len());
                                collected.extend_from_slice(&buf[..take]);
                            }
                        }
                        Err(_) => break,
                    }
                }
            }
            String::from_utf8_lossy(&collected).trim().to_string()
        }));

        Ok(Self {
            child: Arc::new(Mutex::new(Some(child))),
            killed: Arc::new(AtomicBool::new(false)),
            stdout: Some(stdout),
            stderr_thread,
            tail: [0u8; 4],
            tail_len: 0,
            eof: false,
            finished: false,
        })
    }

    pub fn kill_handle(&self) -> PcmKillHandle {
        PcmKillHandle {
            child: Arc::clone(&self.child),
            killed: Arc::clone(&self.killed),
        }
    }

    /// Reads up to `max_samples` 16 kHz mono f32 samples while preserving 4-byte `f32le` alignment
    /// across partial OS pipe reads. Returns `Ok(None)` on EOF.
    pub fn read_samples(&mut self, max_samples: usize) -> Result<Option<Vec<f32>>, String> {
        if self.eof {
            return Ok(None);
        }
        let max_samples = max_samples.max(1);
        let Some(stdout) = self.stdout.as_mut() else {
            self.eof = true;
            return Ok(None);
        };

        let mut raw = vec![0u8; max_samples * 4];
        loop {
            if self.tail_len > 0 {
                raw[..self.tail_len].copy_from_slice(&self.tail[..self.tail_len]);
            }
            let read_res = stdout.read(&mut raw[self.tail_len..]);
            match read_res {
                Ok(0) => {
                    self.eof = true;
                    self.tail_len = 0;
                    return Ok(None);
                }
                Ok(n) => {
                    let total_bytes = self.tail_len + n;
                    let sample_count = total_bytes / 4;
                    let rem = total_bytes % 4;

                    if rem > 0 {
                        self.tail[..rem].copy_from_slice(&raw[sample_count * 4..total_bytes]);
                    }
                    self.tail_len = rem;

                    if sample_count == 0 {
                        // Partial 1..3 bytes read; read again to complete at least one f32 sample.
                        continue;
                    }

                    let mut out = Vec::with_capacity(sample_count);
                    for chunk in raw[..sample_count * 4].chunks_exact(4) {
                        out.push(f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
                    }
                    return Ok(Some(out));
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    self.eof = true;
                    return Err(format!("failed reading ffmpeg PCM stream: {e}"));
                }
            }
        }
    }

    /// Waits for `ffmpeg` to exit and returns `Err` with bounded stderr if exit status was non-zero.
    pub fn finish_and_check(&mut self) -> Result<(), String> {
        if self.finished {
            return Ok(());
        }
        self.finished = true;
        self.stdout.take();

        let status = {
            let mut guard = self.child.lock().expect("ffmpeg child lock poisoned");
            guard.take().map(|mut ch| ch.wait())
        };

        let stderr_msg = self
            .stderr_thread
            .take()
            .and_then(|h| h.join().ok())
            .unwrap_or_default();

        if self.killed.load(Ordering::SeqCst) {
            return Err("ffmpeg terminated".to_string());
        }

        match status {
            Some(Ok(st)) if st.success() => Ok(()),
            Some(Ok(st)) => Err(if stderr_msg.is_empty() {
                format!("ffmpeg exited with status {st}")
            } else {
                format!("ffmpeg error: {stderr_msg}")
            }),
            Some(Err(e)) => Err(format!("failed waiting for ffmpeg: {e}")),
            None => Ok(()),
        }
    }
}

impl Drop for PcmDecoder {
    fn drop(&mut self) {
        self.stdout.take();
        if !self.finished {
            self.finished = true;
            if let Ok(mut guard) = self.child.lock()
                && let Some(mut ch) = guard.take()
            {
                let _ = ch.kill();
                let _ = ch.wait();
            }
        }
        if let Some(h) = self.stderr_thread.take() {
            let _ = h.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    #[test]
    fn parses_ffprobe_duration_and_media_type() {
        let video_out = "codec_type=video\ncodec_type=audio\nduration=123.456\n";
        let probe = parse_ffprobe_output(video_out);
        assert_eq!(probe.media_type, "video");
        assert!((probe.duration_secs.unwrap() - 123.456).abs() < 0.001);

        let audio_na = "codec_type=audio\nduration=N/A\n";
        let probe_na = parse_ffprobe_output(audio_na);
        assert_eq!(probe_na.media_type, "audio");
        assert_eq!(probe_na.duration_secs, None);

        let cover = "codec_type=audio\nDISPOSITION:attached_pic=0\ncodec_type=video\nDISPOSITION:attached_pic=1\nduration=10.0\n";
        let probe_cover = parse_ffprobe_output(cover);
        assert_eq!(probe_cover.media_type, "audio");
        assert!(probe_cover.has_audio);
        assert!(!parse_ffprobe_output("codec_type=video\nduration=5\n").has_audio);

        let zero_dur = "codec_type=audio\nduration=0.000\n";
        assert_eq!(parse_ffprobe_output(zero_dur).duration_secs, None);
    }

    #[test]
    fn spawns_ffmpeg_and_decodes_synthetic_wav() {
        let cfg = crate::config::parse_args(std::iter::empty::<&str>()).expect("default cfg");
        if !cfg.ffmpeg_bin.is_file() && command(&cfg.ffmpeg_bin).arg("-version").output().is_err() {
            return;
        }

        let tmp_dir = std::env::temp_dir().join(format!("tinyasr_tool_ffmpeg_test_{}", std::process::id()));
        fs::create_dir_all(&tmp_dir).unwrap();
        let wav_path: PathBuf = tmp_dir.join("tone_тест.wav");

        let gen_status = command(&cfg.ffmpeg_bin)
            .args([
                "-nostdin",
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=0.5",
                "-ar",
                "16000",
                "-ac",
                "1",
            ])
            .arg(&wav_path)
            .status()
            .expect("generate wav");
        assert!(gen_status.success());

        let probe = probe_media(&cfg, &wav_path).expect("probe wav");
        assert_eq!(probe.media_type, "audio");
        assert!(probe.duration_secs.unwrap() > 0.4);

        let mut dec = PcmDecoder::spawn(&cfg, &wav_path, 0.0).expect("spawn pcm decoder");
        let mut samples = Vec::new();
        while let Some(chunk) = dec.read_samples(1024).expect("read chunk") {
            samples.extend_from_slice(&chunk);
        }
        dec.finish_and_check().expect("ffmpeg exit 0");
        assert!(samples.len() >= 7000 && samples.len() <= 9000);

        // Corrupt file should fail cleanly with bounded stderr error
        let bad_path = tmp_dir.join("corrupt.mp4");
        fs::write(&bad_path, b"not a valid media container").unwrap();
        let mut bad_dec = PcmDecoder::spawn(&cfg, &bad_path, 0.0).expect("spawn on corrupt");
        while let Ok(Some(_)) = bad_dec.read_samples(1024) {}
        assert!(bad_dec.finish_and_check().is_err());

        let _ = fs::remove_dir_all(&tmp_dir);
    }
}
