use std::env;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

pub const DEFAULT_PORT: u16 = 8765;
/// More than eight threads add almost no speed (memory and heat are the bottleneck)
/// but take the processor away from the interface and the player.
const MAX_DEFAULT_THREADS: usize = 8;
pub const FALLBACK_FFMPEG: &str = r"C:\ffmpeg\bin\ffmpeg.exe";
pub const FALLBACK_FFPROBE: &str = r"C:\ffmpeg\bin\ffprobe.exe";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Own Windows window.
    Window,
    /// Server and a browser tab.
    Browser,
    /// Server only.
    Serve,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub port: u16,
    pub strict_port: bool,
    pub models_dir: PathBuf,
    pub data_dir: PathBuf,
    pub dev_web: Option<PathBuf>,
    pub mode: Mode,
    /// Files from the command line ("Open with").
    pub files: Vec<PathBuf>,
    pub threads: usize,
    pub ffmpeg_bin: PathBuf,
    pub ffprobe_bin: PathBuf,
}

impl Config {
    pub fn from_env_and_args() -> Result<Self, String> {
        parse_args(env::args().skip(1))
    }

    pub fn asr_model_path(&self) -> PathBuf {
        self.models_dir.join("en-ru-uk.tzf")
    }

    /// The neural network for notes, next to the library: `<root>/llm` for `<root>/tinyasr/models`.
    pub fn llm_dir(&self) -> PathBuf {
        self.models_dir.ancestors().nth(2).unwrap_or(&self.models_dir).join("llm")
    }

    pub fn vad_model_path(&self) -> PathBuf {
        self.models_dir.join("silero_vad.onnx")
    }

    pub fn lid_model_path(&self) -> PathBuf {
        self.models_dir.join("tinylid.bin")
    }

    pub fn para_model_path(&self) -> PathBuf {
        self.models_dir.join("tinypar.tpar")
    }
}

/// Normalizes a path using `std::path::absolute` and strips any Windows verbatim
/// `\\?\` prefix (`\\?\D:\...` -> `D:\...`, `\\?\UNC\...` -> `\\...`).
/// Never uses `fs::canonicalize` so non-existent paths and user-visible drive letters are preserved.
pub fn normalize_path(p: &Path) -> PathBuf {
    let abs = match std::path::absolute(p) {
        Ok(a) => a,
        Err(_) => p.to_path_buf(),
    };
    strip_verbatim_prefix(&abs)
}

pub fn strip_verbatim_prefix(p: &Path) -> PathBuf {
    let s = p.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        p.to_path_buf()
    }
}

pub fn parse_args<I, S>(args: I) -> Result<Config, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut port = DEFAULT_PORT;
    let mut strict_port = false;
    let mut models_dir: Option<PathBuf> = None;
    let mut data_dir: Option<PathBuf> = None;
    let mut dev_web: Option<PathBuf> = None;
    let mut mode = Mode::Window;
    let mut files = Vec::new();
    let mut threads = default_threads();

    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        let a = arg.as_ref();
        match a {
            "--port" => {
                let v = iter
                    .next()
                    .ok_or_else(|| "missing value for --port".to_string())?;
                port = v
                    .as_ref()
                    .parse::<u16>()
                    .map_err(|_| format!("invalid --port value: {}", v.as_ref()))?;
                if port == 0 {
                    return Err("--port must be in 1..=65535".to_string());
                }
            }
            "--strict-port" => strict_port = true,
            "--models-dir" => {
                let v = iter
                    .next()
                    .ok_or_else(|| "missing value for --models-dir".to_string())?;
                models_dir = Some(normalize_path(Path::new(v.as_ref())));
            }
            "--data-dir" => {
                let v = iter
                    .next()
                    .ok_or_else(|| "missing value for --data-dir".to_string())?;
                data_dir = Some(normalize_path(Path::new(v.as_ref())));
            }
            "--dev-web" => {
                let v = iter
                    .next()
                    .ok_or_else(|| "missing value for --dev-web".to_string())?;
                dev_web = Some(normalize_path(Path::new(v.as_ref())));
            }
            "--open" | "--browser" => mode = Mode::Browser,
            "--serve" => mode = Mode::Serve,
            "--threads" => {
                let v = iter
                    .next()
                    .ok_or_else(|| "missing value for --threads".to_string())?;
                threads = v
                    .as_ref()
                    .parse::<usize>()
                    .map_err(|_| format!("invalid --threads value: {}", v.as_ref()))?;
                if threads == 0 {
                    return Err("--threads must be >= 1".to_string());
                }
            }
            other => {
                if let Some(val) = other.strip_prefix("--port=") {
                    port = val
                        .parse::<u16>()
                        .map_err(|_| format!("invalid --port value: {val}"))?;
                    if port == 0 {
                        return Err("--port must be in 1..=65535".to_string());
                    }
                } else if let Some(val) = other.strip_prefix("--models-dir=") {
                    models_dir = Some(normalize_path(Path::new(val)));
                } else if let Some(val) = other.strip_prefix("--data-dir=") {
                    data_dir = Some(normalize_path(Path::new(val)));
                } else if let Some(val) = other.strip_prefix("--dev-web=") {
                    dev_web = Some(normalize_path(Path::new(val)));
                } else if let Some(val) = other.strip_prefix("--threads=") {
                    threads = val
                        .parse::<usize>()
                        .map_err(|_| format!("invalid --threads value: {val}"))?;
                    if threads == 0 {
                        return Err("--threads must be >= 1".to_string());
                    }
                } else if !other.starts_with('-') {
                    files.push(normalize_path(Path::new(other)));
                } else {
                    return Err(format!("unknown argument: {other}"));
                }
            }
        }
    }

    let models_dir = models_dir.unwrap_or_else(default_models_dir);
    let data_dir = data_dir.unwrap_or_else(default_data_dir);
    let ffmpeg_bin = resolve_tool("TINYASR_TOOL_FFMPEG", "ffmpeg.exe", Path::new(FALLBACK_FFMPEG));
    let ffprobe_bin = resolve_tool("TINYASR_TOOL_FFPROBE", "ffprobe.exe", Path::new(FALLBACK_FFPROBE));

    Ok(Config {
        port,
        strict_port,
        models_dir,
        data_dir,
        dev_web,
        mode,
        files,
        threads,
        ffmpeg_bin,
        ffprobe_bin,
    })
}

pub fn default_threads() -> usize {
    let logical = std::thread::available_parallelism().map_or(4, |n| n.get());
    (logical / 2).clamp(1, MAX_DEFAULT_THREADS)
}

fn default_models_dir() -> PathBuf {
    let candidates = [
        Path::new("tinyasr/models"),
        Path::new("../tinyasr/models"),
    ];
    for c in candidates {
        if c.is_dir() {
            return normalize_path(c);
        }
    }
    if let Ok(exe) = env::current_exe() {
        for anc in exe.ancestors().skip(1).take(5) {
            let p = anc.join("tinyasr").join("models");
            if p.is_dir() {
                return normalize_path(&p);
            }
        }
    }
    normalize_path(Path::new("tinyasr/models"))
}

fn default_data_dir() -> PathBuf {
    if let Ok(exe) = env::current_exe() {
        for anc in exe.ancestors().skip(1).take(5) {
            if anc.join("tinyasr").is_dir() {
                return normalize_path(&anc.join("data"));
            }
        }
    }
    if Path::new("../tinyasr").is_dir() {
        return normalize_path(Path::new("../data"));
    }
    normalize_path(Path::new("data"))
}

pub fn resolve_tool(env_var: &str, exe_name: &str, fallback: &Path) -> PathBuf {
    resolve_tool_with_env(
        env::var_os(env_var),
        env::var_os("PATH"),
        exe_name,
        fallback,
    )
}

pub fn resolve_tool_with_env(
    override_val: Option<OsString>,
    path_val: Option<OsString>,
    exe_name: &str,
    fallback: &Path,
) -> PathBuf {
    if let Some(val) = override_val {
        let s = val.to_string_lossy();
        let trimmed = s.trim();
        if !trimmed.is_empty() {
            return normalize_path(Path::new(trimmed));
        }
    }

    if let Some(paths) = path_val {
        let stem = Path::new(exe_name)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(exe_name);
        for dir in env::split_paths(&paths) {
            let candidate = dir.join(exe_name);
            if candidate.is_file() {
                return normalize_path(&candidate);
            }
            let alt = dir.join(stem);
            if alt.is_file() {
                return normalize_path(&alt);
            }
        }
    }

    if fallback.is_file() {
        return normalize_path(fallback);
    }

    PathBuf::from(exe_name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_windows_verbatim_prefixes() {
        assert_eq!(
            strip_verbatim_prefix(Path::new(r"\\?\D:\tool\data")),
            PathBuf::from(r"D:\tool\data")
        );
        assert_eq!(
            strip_verbatim_prefix(Path::new(r"\\?\UNC\server\share\file.mp4")),
            PathBuf::from(r"\\server\share\file.mp4")
        );
        assert_eq!(
            strip_verbatim_prefix(Path::new(r"D:\Lectures\лекция.mp4")),
            PathBuf::from(r"D:\Lectures\лекция.mp4")
        );
    }

    #[test]
    fn parse_cli_flags() {
        let cfg = parse_args([
            "--port",
            "9000",
            "--strict-port",
            "--models-dir",
            r"D:\tool\tinyasr\models",
            r"--data-dir=D:\tool\data",
            "--dev-web",
            r"D:\tool\web",
            "--open",
            "--threads=4",
        ])
        .expect("parse args");

        assert_eq!(cfg.port, 9000);
        assert!(cfg.strict_port);
        assert_eq!(cfg.models_dir, PathBuf::from(r"D:\tool\tinyasr\models"));
        assert_eq!(cfg.data_dir, PathBuf::from(r"D:\tool\data"));
        assert_eq!(
            cfg.dev_web,
            Some(PathBuf::from(r"D:\tool\web"))
        );
        assert_eq!(cfg.mode, Mode::Browser);
        assert_eq!(cfg.threads, 4);
    }

    #[test]
    fn parse_cli_rejects_invalid() {
        assert!(parse_args(["--port", "0"]).is_err());
        assert!(parse_args(["--threads", "0"]).is_err());
        assert!(parse_args(["--unknown-flag"]).is_err());
        assert!(parse_args(["--port"]).is_err());
    }

    #[test]
    fn tool_resolution_precedence() {
        let resolved = resolve_tool_with_env(
            Some(OsString::from(r"D:\custom\ffmpeg.exe")),
            None,
            "ffmpeg.exe",
            Path::new(FALLBACK_FFMPEG),
        );
        assert_eq!(resolved, PathBuf::from(r"D:\custom\ffmpeg.exe"));

        let fallback = resolve_tool_with_env(
            None,
            Some(OsString::from(r"D:\nonexistent-path-12345")),
            "ffmpeg.exe",
            Path::new(FALLBACK_FFMPEG),
        );
        if Path::new(FALLBACK_FFMPEG).is_file() {
            assert_eq!(fallback, PathBuf::from(FALLBACK_FFMPEG));
        } else {
            assert_eq!(fallback, PathBuf::from("ffmpeg.exe"));
        }
    }
}
