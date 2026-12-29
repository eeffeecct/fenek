//! A language model on this computer: starts `llama-server` from llama.cpp, talks to it and stops it.
//!
//! The model takes about three gigabytes of memory, so it runs only while there is work for it.

use std::fs;
use std::hash::{BuildHasher, Hasher, RandomState};
use std::io::{ErrorKind, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use crate::json::{JsonValue, escape_json, parse_json};
use crate::platform;

/// Tokens of a request together with the answer.
pub const CONTEXT: usize = 8192;
/// Reading the model from a slow disk takes the longest.
const START_TIMEOUT: Duration = Duration::from_secs(120);
/// How often to check whether the work was cancelled while the model is silent.
const TICK: Duration = Duration::from_millis(200);

#[derive(Debug, PartialEq, Eq)]
pub enum LlmError {
    Cancelled,
    Failed(String),
}

pub struct Question<'a> {
    pub system: &'a str,
    pub user: &'a str,
    /// The form of the answer, GBNF.
    pub grammar: &'a str,
    pub max_tokens: usize,
    pub seed: u32,
}

/// What the model has done since the last time.
pub enum Piece<'a> {
    /// It is still reading; the share it has read, from 0 to 1.
    Read(f32),
    Text(&'a str),
}

fn failed(why: impl std::fmt::Display) -> LlmError {
    LlmError::Failed(format!("The neural network did not answer: {why}"))
}

/// Where the program and the model are, if they have been downloaded. Any `.gguf` file will do as the model:
/// to try another one, put it into the folder instead of the old one.
pub fn find(dir: &Path) -> Option<(PathBuf, PathBuf)> {
    let program = dir.join("llama").join("llama-server.exe");
    let model = fs::read_dir(dir.join("model"))
        .ok()?
        .flatten()
        .map(|f| f.path())
        .filter(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("gguf")))
        .max()?;
    program.is_file().then_some((program, model))
}

/// A running model. Stops when dropped.
pub struct Llm {
    child: Child,
    port: u16,
    key: String,
}

impl Llm {
    pub fn start(dir: &Path, cancelled: &dyn Fn() -> bool) -> Result<Self, LlmError> {
        let (program, model) = find(dir).ok_or_else(|| LlmError::Failed("The neural network is not downloaded".to_string()))?;
        let port = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).and_then(|l| l.local_addr()).map_err(failed)?.port();
        // Other programs and pages in the browser do not know the key, so the model works only for us.
        let key = format!("{:016x}{:016x}", RandomState::new().build_hasher().finish(), RandomState::new().build_hasher().finish());
        let cores = thread::available_parallelism().map_or(4, |n| n.get());
        let child = platform::background_command(&program)
            .arg("-m")
            .arg(&model)
            .args(["--host", "127.0.0.1", "--port", &port.to_string(), "--offline", "--no-ui"])
            // Without the file itself in memory next to the prepared weights it takes 3.2 GB instead of 4.4.
            .args(["-lm", "none"])
            // One request at a time and no copies of old ones in memory.
            .args(["-c", &CONTEXT.to_string(), "-np", "1", "-cram", "0", "-b", "512", "--reasoning-budget", "0"])
            .args(["-t", &writing_threads(cores).to_string(), "-tb", &reading_threads(cores).to_string()])
            .env("LLAMA_API_KEY", &key)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(failed)?;
        platform::stop_with_us(&child);

        let mut llm = Self { child, port, key };
        let began = Instant::now();
        while !llm.is_ready() {
            if cancelled() {
                return Err(LlmError::Cancelled);
            }
            if let Ok(Some(status)) = llm.child.try_wait() {
                return Err(failed(status));
            }
            if began.elapsed() > START_TIMEOUT {
                return Err(failed("timeout"));
            }
            thread::sleep(TICK);
        }
        Ok(llm)
    }

    fn is_ready(&self) -> bool {
        let Ok(mut stream) = TcpStream::connect((Ipv4Addr::LOCALHOST, self.port)) else { return false };
        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
        let mut answer = [0u8; 12];
        stream.write_all(b"GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n").is_ok()
            && stream.read_exact(&mut answer).is_ok()
            && answer.ends_with(b"200")
    }

    /// Asks the model and hands over the answer piece by piece.
    pub fn ask(
        &self,
        question: &Question,
        cancelled: &dyn Fn() -> bool,
        on_piece: &mut dyn FnMut(Piece),
    ) -> Result<(), LlmError> {
        let body = format!(
            "{{\"messages\":[{{\"role\":\"system\",\"content\":{}}},{{\"role\":\"user\",\"content\":{}}}],\"grammar\":{},\
             \"max_tokens\":{},\"seed\":{},\"temperature\":0.2,\"stream\":true,\"return_progress\":true,\
             \"chat_template_kwargs\":{{\"enable_thinking\":false}}}}",
            escape_json(question.system),
            escape_json(question.user),
            escape_json(question.grammar),
            question.max_tokens,
            question.seed
        );
        let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, self.port)).map_err(failed)?;
        stream.set_read_timeout(Some(TICK)).map_err(failed)?;
        write!(
            stream,
            "POST /v1/chat/completions HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {}\r\n\
             Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            self.key,
            body.len()
        )
        .map_err(failed)?;

        let mut answer = Answer::default();
        let mut buf = [0u8; 8192];
        loop {
            if cancelled() {
                return Err(LlmError::Cancelled); // the server notices the closed connection and stops
            }
            match stream.read(&mut buf) {
                Ok(0) => return if answer.done { Ok(()) } else { Err(failed("connection closed")) },
                Ok(n) => {
                    answer.push(&buf[..n], on_piece)?;
                    if answer.done {
                        return Ok(());
                    }
                }
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
                Err(e) => return Err(failed(e)),
            }
        }
    }
}

impl Drop for Llm {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Writing is limited by the speed of memory: on 16 threads it is no faster than on 4.
fn writing_threads(cores: usize) -> usize {
    (cores / 4).clamp(2, 8)
}

/// Reading is limited by the processor itself, but half of the threads give almost all of the speed.
fn reading_threads(cores: usize) -> usize {
    (cores / 2).clamp(2, 16)
}

/// The answer of the server as it arrives: HTTP headers, then chunks with events inside.
#[derive(Default)]
struct Answer {
    raw: Vec<u8>,
    /// Bytes of the current chunk that have not arrived yet; `None` until the headers are over.
    chunk: Option<usize>,
    ok: bool,
    text: Vec<u8>,
    done: bool,
}

impl Answer {
    fn push(&mut self, bytes: &[u8], on_piece: &mut dyn FnMut(Piece)) -> Result<(), LlmError> {
        self.raw.extend_from_slice(bytes);
        if self.chunk.is_none() {
            let Some(end) = find_bytes(&self.raw, b"\r\n\r\n") else { return Ok(()) };
            let head = String::from_utf8_lossy(&self.raw[..end]).to_ascii_lowercase();
            self.ok = head.lines().next().is_some_and(|l| l.split(' ').nth(1) == Some("200"));
            if !head.contains("transfer-encoding: chunked") {
                return Err(failed(String::from_utf8_lossy(&self.raw[end..]).trim().chars().take(200).collect::<String>()));
            }
            self.raw.drain(..end + 4);
            self.chunk = Some(0);
        }
        while !self.raw.is_empty() {
            let left = self.chunk.unwrap_or(0);
            if left > 0 {
                let n = left.min(self.raw.len());
                self.text.extend(self.raw.drain(..n));
                self.chunk = Some(left - n);
                continue;
            }
            // The size of the next chunk on a line of its own; an empty line ends the previous chunk.
            let Some(end) = find_bytes(&self.raw, b"\r\n") else { break };
            let line = String::from_utf8_lossy(&self.raw[..end]).into_owned();
            self.raw.drain(..end + 2);
            if !line.is_empty() {
                let size = line.split(';').next().unwrap_or("").trim();
                self.chunk = Some(usize::from_str_radix(size, 16).map_err(failed)?);
            }
        }
        while let Some(end) = self.text.iter().position(|b| *b == b'\n') {
            let line = String::from_utf8_lossy(&self.text[..end]).trim_end().to_string();
            self.text.drain(..=end);
            self.event(&line, on_piece)?;
        }
        Ok(())
    }

    fn event(&mut self, line: &str, on_piece: &mut dyn FnMut(Piece)) -> Result<(), LlmError> {
        if !self.ok || line.starts_with("error:") {
            return Err(failed(line.chars().take(200).collect::<String>()));
        }
        let Some(data) = line.strip_prefix("data: ") else { return Ok(()) };
        if data == "[DONE]" {
            self.done = true;
            return Ok(());
        }
        let json = parse_json(data).map_err(failed)?;
        if let Some(error) = json.get("error") {
            return Err(failed(error.get("message").and_then(JsonValue::as_str).unwrap_or(data)));
        }
        if let Some(progress) = json.get("prompt_progress") {
            let num = |k: &str| progress.get(k).and_then(JsonValue::as_f32).unwrap_or(0.0);
            on_piece(Piece::Read((num("processed") / num("total").max(1.0)).min(1.0)));
        }
        let piece = json
            .get("choices")
            .and_then(JsonValue::as_array)
            .and_then(|c| c.first())
            .and_then(|c| c.get("delta"))
            .and_then(|d| d.get("content"))
            .and_then(JsonValue::as_str);
        if let Some(piece) = piece.filter(|p| !p.is_empty()) {
            on_piece(Piece::Text(piece));
        }
        Ok(())
    }
}

fn find_bytes(where_: &[u8], what: &[u8]) -> Option<usize> {
    where_.windows(what.len()).position(|w| w == what)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(parts: &[&[u8]]) -> (Result<(), LlmError>, String, bool) {
        let mut answer = Answer::default();
        let mut text = String::new();
        let mut result = Ok(());
        for part in parts {
            result = answer.push(part, &mut |piece| {
                if let Piece::Text(t) = piece {
                    text.push_str(t);
                }
            });
            if result.is_err() {
                break;
            }
        }
        (result, text, answer.done)
    }

    #[test]
    fn answer_is_put_together_from_any_pieces() {
        let events = "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":null}}]}\n\n\
                      data: {\"choices\":[{\"delta\":{\"content\":\"Прив\"}}]}\n\n\
                      data: {\"choices\":[{\"delta\":{\"content\":\"ет\"}}]}\n\ndata: [DONE]\n\n";
        let mut http = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
        for piece in events.as_bytes().chunks(37) {
            http.extend(format!("{:x}\r\n", piece.len()).bytes());
            http.extend(piece);
            http.extend(b"\r\n");
        }
        http.extend(b"0\r\n\r\n");
        for size in [1, 7, 1000] {
            let parts: Vec<&[u8]> = http.chunks(size).collect();
            assert_eq!(read(&parts), (Ok(()), "Привет".to_string(), true), "pieces of {size}");
        }
    }

    #[test]
    fn errors_are_passed_on() {
        let (result, ..) = read(&[b"HTTP/1.1 400 Bad Request\r\nContent-Length: 20\r\n\r\n{\"error\":\"too long\"}"]);
        assert_eq!(result, Err(LlmError::Failed("The neural network did not answer: {\"error\":\"too long\"}".to_string())));
    }

    #[test]
    fn nothing_is_found_in_an_empty_folder() {
        assert_eq!(find(Path::new("no-such-folder")), None);
    }
}
