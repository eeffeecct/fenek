# fenek

Offline speech-to-text for audio, video and songs. Russian, English and Ukrainian, files of any length, nothing leaves your computer.

```powershell
.\start.bat lecture.mp4 interview.mp3 song.flac
```

The files go into a queue, and the text appears in the program window while it is being recognized.

![Fenek window: recordings on the left, a transcript in English and Russian on the right](docs/window.jpg)

- One hour of speech takes about 40 seconds on a laptop with a Core i5-13500H, no GPU needed.
- The language is detected for every phrase, so English and Russian can alternate in one file.
- Songs get their own mode, it turns on automatically.
- Exports to TXT (with or without timestamps), SRT and VTT.
- Unfinished work continues after a restart.
- Player, search across all recordings, interface in English and Russian.

## Install

There are no prebuilt binaries yet. You need Windows 10 or 11 with [WebView2](https://developer.microsoft.com/microsoft-edge/webview2/) (Windows 11 already has it), [Git](https://git-scm.com), a recent [Rust](https://rustup.rs) with the Visual Studio C++ build tools (tested with 1.101), and ffmpeg:

```powershell
winget install Gyan.FFmpeg
git clone https://github.com/eeffeecct/fenek.git
cd fenek
.\start.bat
```

The first run downloads the models (about 40 MB) and builds the program. After that it starts at once.

## Usage

```
start.bat [OPTIONS] [FILE]...

  FILE                 audio or video, anything ffmpeg can read
  --serve              run the local server only, without a window
  --browser            open the interface in the browser
  --port PORT          port of the server (default: 8765)
  --threads N          number of threads (default: half of the available ones, at most 8)
  --data-dir PATH      where transcripts and settings are kept (default: data)
  --models-dir PATH    where the models are (default: tinyasr\models)
  --rebuild            build the program again, for example after git pull
```

`FENEK_FFMPEG` and `FENEK_FFPROBE` set the paths to ffmpeg and ffprobe if they are not in `PATH`.

`create-shortcut.bat` puts a shortcut on the desktop, files can be dropped on it.

### From scripts

With `--serve` everything works over HTTP. The server accepts connections from this computer only.

```powershell
$api = 'http://127.0.0.1:8765/api'
$job = Invoke-RestMethod "$api/jobs/local" -Method Post -ContentType 'application/json' -Body '{"paths": ["D:/lecture.mp4"], "lang": "auto"}'
$id = $job.items[0].id

(Invoke-RestMethod "$api/history/$id").status                                  # queued, processing, done, error
Invoke-WebRequest "$api/history/$id/export?format=srt" -OutFile lecture.srt    # txt, timed, srt, vtt
```

`lang` is `auto`, `ru`, `en` or `uk`.

## Songs

A speech detector usually stands in front of the model, and it takes singing over a loud beat for music without words. So fenek listens to music in full, in overlapping windows, and builds one text out of them, trusting the words that match in several windows. It stays silent on instrumentals.

The words are still approximate. Choruses usually come out well, while fast rap and auto-tuned vocals are often written down by sound. A four-minute song takes about 15 seconds.

In speech with heavy background noise a few extra short words may slip in.

## Development

Rust for the program, plain HTML, CSS and JavaScript for the interface, no bundler. Run `start.bat` once first, it downloads the library.

```powershell
cd tinyasr-web
cargo test --release
cargo run --release -- --dev-web web
```

`--dev-web` reads the page from disk, so changes in `web` are visible without a rebuild. The integration tests need ffmpeg and the Russian and English voices of Windows: they record speech for themselves.

| Path | What is inside |
|---|---|
| `src/asr.rs` | running the model, choosing the language, sharing work between threads |
| `src/segment.rs` | cutting a recording into blocks, telling music from speech |
| `src/music.rs` | building the text of a song from several passes |
| `src/jobs.rs`, `src/storage.rs` | queue, history, continuing after a restart |
| `src/server.rs`, `src/window.rs` | local server and the Windows window |
| `web/` | interface, translations are in `lang.js` |

## Credits and license

Speech is recognized by [TinyASR](https://github.com/dkaraush/tinyasr) (GPL-3.0), pauses are found by [Silero VAD](https://github.com/snakers4/silero-vad) (MIT). The project is not affiliated with Telegram.

The fennec is the smallest fox with the biggest ears, hence the name.

[GPL-3.0](LICENSE) or later.
