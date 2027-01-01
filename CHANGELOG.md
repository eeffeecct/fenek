# Changelog

## Unreleased

- The program is called TinyASR Tool now, before that it was Fenek. The settings `FENEK_FFMPEG` and `FENEK_FFPROBE` are `TINYASR_TOOL_FFMPEG` and `TINYASR_TOOL_FFPROBE`.
- Recording from the microphone: the text appears while you speak.
- The text can be corrected in the window, with undo.
- Notes: a summary and the main points by topic, written by a neural network on this computer. They are in the language of the recording, Russian or English can be picked instead.
- Over 70 other languages, their models are downloaded when needed.
- Ukrainian is no longer detected automatically, it is in the list of other languages.
- Talk with noise or an even voice is no longer transcribed the slow way meant for songs: an hour of such a lecture takes about 40 seconds instead of a minute.

## 1.0.0 – 2026-12-29

First release.

- Transcribes audio and video of any length in Russian, English and Ukrainian, including mixed speech.
- A separate mode for songs.
- List of recordings, player, search, export to TXT, SRT and VTT.
- Continues unfinished work after a restart.
- Interface in English and Russian.
