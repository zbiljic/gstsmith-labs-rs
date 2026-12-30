# GStreamer TinyASR plugin

The `tinyasr` plugin provides `tinyasrtranscriber`, which transcribes speech
in 75 languages into timed text cues with
[TinyASR](https://huggingface.co/TelegramMessenger/TinyASR) models. They run
on the CPU in the element's process, and each language's model, 30–38 MiB,
is downloaded when it is first needed.

Requires GStreamer 1.24 or newer. Experimental; tested on Linux arm64
with the TinyASR commit `Cargo.toml` pins.

## License

**This plugin is GPL-3.0-or-later**, unlike the rest of the workspace.
The upstream [`tinyasr`](https://github.com/dkaraush/tinyasr) code and models
are licensed under Apache-2.0.

Cargo fetches the crate from a repository that also holds the models.
The first build of any crate in this workspace downloads about 2 GB for it
and keeps 3.3 GB.

To remove the plugin, delete this directory and its entries in the root
`Cargo.toml`, `deny.toml`, `README.md`, `ci/check-cargo-c-packages.sh`,
`.github/workflows/ci.yml` and `.github/renovate.json`.

## `tinyasrtranscriber`

Speech to text: 16 kHz mono F32LE in (put `audioconvert ! audioresample`
before it), `text/x-raw,format=utf8` cues out. Klass `Text/Audio/Filter`,
long name `Transcriber`, rank none.

The element transcribes overlapping windows of the audio, stitches them so
that each word is committed once, groups the words into cues and covers
silence with GAP events. With `chunk-duration=0` it transcribes the whole
recording at EOS instead, which is more accurate. Each window posts a
`tinyasrtranscriber` element message with its timing, words and cues.

The model can write nothing for a phrase it hears well in shorter audio, most
often after a pause. So where the voice detector hears at least 0.4 s of
speech and the window has no word, that stretch is transcribed once more with
1 s of audio on either side. Hesitations such as "um" are still mostly left
out.

- **Choosing a language.** `language` takes a code or tag, such as `en`,
  `de-AT` or `zh-Hant`. A script picks how the text is written: `sr` is
  Serbian in Cyrillic, `sr-Latn` in Latin. It can change while playing, from
  the next window on, and downloads the model if it is missing. An unknown
  one is then ignored with a warning; one whose model cannot be downloaded is
  an error.
- **Languages written without spaces.** Chinese, Cantonese, Japanese, Thai and
  Lao are timed by character, so a long sentence can be committed in parts. A
  full cue ends at a space if it can; a long phrase without one can be cut
  inside a word.
- **Detecting it.** Without `language`, the element detects the language of
  each window and changes after two windows in a row agree; each new stream
  or seek starts over. With `chunk-duration=0` a recording gets one language.
  List the languages to expect in `allowed-languages`: close languages are
  easily confused, such as Serbian, Bosnian and Croatian. Words around
  a change of language come out wrong, since a window is transcribed in one
  language. If the model of a detected language cannot be downloaded, the
  element warns and detects only among the models it has until it is started
  again.
- **Model files.** They come from TinyASR's GitHub repository at a pinned
  commit, are checked against their SHA-256 and kept unpacked in
  `model-dir`. The one for `language`, or without it those for
  `allowed-languages`, are downloaded before the element starts. That blocks
  its state change, which cannot be cancelled, for up to 10 minutes a file;
  `GST_DEBUG=tinyasrtranscriber:4` shows it. Any other is downloaded when it
  is needed and holds up the streaming thread, which stopping or a flushing
  seek interrupts. For offline use, fill the directory once and set
  `download=false`; detection is then among the models there.
- **Live sources.** Put a `queue` before the element: transcription runs on
  the streaming thread. With the defaults, on 10 minutes of Serbian
  television, cues left after a median of 6 s of audio from their first
  word, and 11 s at most.

### Properties

| Property | Default | Meaning |
| --- | --- | --- |
| `language` | empty (detect) | spoken language; can change while playing |
| `language-code` | empty (detect) | the same setting, under the name `transcriberbin` sets |
| `allowed-languages` | empty (all) | comma-separated languages to detect among |
| `model-dir` | `gstsmith/tinyasr/<commit>` in the user's cache directory | where the model files are |
| `download` | true | download missing model files; otherwise they are an error |
| `threads` | 0 (up to 4) | inference threads |
| `chunk-duration` | 2000 | ms of new audio per window; 0 transcribes at EOS |
| `context-duration` | 10000 | ms of committed audio repeated before each window |
| `holdback` | 1000 | ms before a window's end where words wait for the next window |
| `agreement` | 2000 | ms before the commit point where words wait for a second, identical transcription, and silence for a second window |
| `max-word-rate` | 10 | words per second above which a cue of two or more words is dropped; 0 keeps every cue |
| `latency` | 0 (automatic) | ms added to LATENCY queries |

Except for the language, properties can change only in the NULL and READY
states.

## Examples

Subtitles for an English recording:

```sh
GST_PLUGIN_PATH="$PWD/target/release" gst-launch-1.0 -q \
  filesrc location=in.wav \
  ! wavparse \
  ! audioconvert \
  ! audioresample \
  ! tinyasrtranscriber language=en chunk-duration=0 \
  ! srtenc \
  ! fdsink
```

Subtitles from a microphone, in English or Serbian in Latin script, as
spoken:

```sh
GST_PLUGIN_PATH="$PWD/target/release" gst-launch-1.0 -q \
  autoaudiosrc \
  ! audioconvert \
  ! audioresample \
  ! queue max-size-time=0 max-size-bytes=0 max-size-buffers=0 \
  ! tinyasrtranscriber allowed-languages=en,sr-Latn \
  ! srtenc \
  ! fdsink sync=false
```

## Development

```sh
cargo test -p gst-plugin-tinyasr --all-targets
```

The tests use a fake model and download nothing.
