# TinyASR Tool

Offline speech-to-text for audio, video, songs and the microphone, built on the [TinyASR](https://github.com/dkaraush/tinyasr) model. Russian, English and over 70 more languages, files of any length, nothing leaves your computer.

```powershell
.\start.bat lecture.mp4 interview.mp3 song.flac
```

The files go into a queue, and the text appears in the program window while it is being recognized.

![Program window: recordings on the left, a transcript in English and Russian on the right](docs/window.jpg)

- One hour of speech takes about 40 seconds on a laptop with a Core i5-13500H, no GPU needed.
- The language is detected for every phrase, so English and Russian can alternate in one file.
- Speech from the microphone is written down while you talk, and the recording can be continued later.
- Mistakes are corrected right in the text, the times of the words are kept.
- Notes on a long recording: a neural network on your computer writes down the main points by topic, no GPU needed.
- Songs get their own mode, it turns on automatically.
- Exports to TXT (with or without timestamps), SRT and VTT.
- Unfinished work continues after a restart.
- Player, search across all recordings, interface in English and Russian.

## Install

There are no prebuilt binaries yet. You need Windows 10 or 11 with [WebView2](https://developer.microsoft.com/microsoft-edge/webview2/) (Windows 11 already has it), [Git](https://git-scm.com), a recent [Rust](https://rustup.rs) with the Visual Studio C++ build tools (tested with 1.101), and ffmpeg:

```powershell
winget install Gyan.FFmpeg
git clone https://github.com/eeffeecct/tinyasr-tool.git
cd tinyasr-tool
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

`TINYASR_TOOL_FFMPEG` and `TINYASR_TOOL_FFPROBE` set the paths to ffmpeg and ffprobe if they are not in `PATH`.

`create-shortcut.bat` puts a shortcut on the desktop, files can be dropped on it.

### From scripts

With `--serve` everything works over HTTP. The server accepts connections from this computer only.

```powershell
$api = 'http://127.0.0.1:8765/api'
$job = Invoke-RestMethod "$api/jobs/local" -Method Post -ContentType 'application/json' -Body '{"paths": ["D:/lecture.mp4"], "lang": "auto"}'
$id = $job.items[0].id

(Invoke-RestMethod "$api/history/$id").status                                  # queued, processing, done, error
Invoke-WebRequest "$api/history/$id/export?format=srt" -OutFile lecture.srt    # txt, timed, srt, vtt, notes

Invoke-RestMethod "$api/notes/$id" -Method Post                                # start writing notes, {"lang": "en"} picks the language
(Invoke-RestMethod "$api/notes/$id").state                                     # queued, working, done, error
```

`lang` is `auto` (Russian and English are told apart), `ru`, `en` or another code from `$api/languages`.

## Languages

Russian and English work at once. For the other languages press "Another language" in the settings. Their models take about 35 MB each and are downloaded when the language is used for the first time; after that they work offline too. Only one of these languages can be used in a recording, they are not detected automatically.

## Notes

The Notes tab of a recording turns the transcript into a short summary and a list of topics with their main points. Every topic has a time: press it to listen to that place. The notes can be copied or saved as Markdown.

The notes are in the language most of the recording is in, Russian or English; the other one can be picked before writing. For recordings in other languages the language of the interface is suggested.

They are written by [Qwen3.5 4B](https://huggingface.co/Qwen/Qwen3.5-4B), which runs in [llama.cpp](https://github.com/ggml-org/llama.cpp) on the processor. Download both once, 2.8 GB:

```powershell
.\prepare.ps1 -Notes
```

On a Core i5-13500H without a graphics card an 88-minute recording takes 10 minutes. The model needs 3.2 GB of memory while it works and is unloaded afterwards; when memory is short, everything takes longer. The work can be stopped and continued, and it pauses while a recording is being transcribed.

A model of this size makes mistakes, so check what matters against the recording. To try another model, put its `.gguf` file into `llm\model` instead of this one.

## Songs

A speech detector usually stands in front of the model, and it takes singing over a loud beat for music without words. So the program listens to music in full, in overlapping windows, and builds one text out of them, trusting the words that match in several windows. It stays silent on instrumentals.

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
| `src/live.rs` | speech from the microphone |
| `src/edit.rs` | corrections by hand: which time belongs to which word |
| `src/languages.rs` | other languages and their models |
| `src/notes.rs`, `src/llm.rs` | notes and the neural network that writes them |
| `src/segment.rs` | cutting a recording into blocks, telling music from speech |
| `src/music.rs` | building the text of a song from several passes |
| `src/jobs.rs`, `src/storage.rs` | queue, history, continuing after a restart |
| `src/server.rs`, `src/window.rs` | local server and the Windows window |
| `web/` | interface, translations are in `lang.js` |

## Credits and license

Speech is recognized by [TinyASR](https://github.com/dkaraush/tinyasr) (GPL-3.0), pauses are found by [Silero VAD](https://github.com/snakers4/silero-vad) (MIT). Notes are written by Qwen3.5 (Apache 2.0) in llama.cpp (MIT), they are downloaded separately. The project is not affiliated with Telegram.

[GPL-3.0](LICENSE) or later.
