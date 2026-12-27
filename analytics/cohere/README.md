# GStreamer Cohere plugin

The `cohere` plugin provides `coheretranscriber`, which transcribes speech
with a [Cohere Transcribe 2.0](https://github.com/second-state/cohere_transcribe_rs)
model into timed text cues. The model runs in the element's process: on
libtorch on Linux and on MLX on macOS.

Requires GStreamer 1.28 or newer. Experimental.

## Building

The model needs a build with `RUSTFLAGS="--cfg cohere"`; any other build
has the element, but it fails at start.

- **Linux:** libtorch 2.7 with headers. Set `LIBTORCH` to it and
  `LIBTORCH_BYPASS_VERSION_CHECK=1` to build, and put its `lib/` on
  `LD_LIBRARY_PATH` to run.
- **macOS:** CMake and Xcode's Metal toolchain. The build fetches and
  compiles MLX, and puts its GPU kernels, `mlx.metallib`, beside the
  plugin in `target/release/`; copy it along wherever the plugin goes.

```sh
RUSTFLAGS="--cfg cohere" cargo build --release -p gst-plugin-cohere
```

## `coheretranscriber`

Speech to text: 16 kHz mono F32LE in (put `audioconvert ! audioresample`
before it), `text/x-raw,format=utf8` cues out. Klass `Text/Audio/Filter`,
long name `Transcriber`, rank none.

`model-dir` is a model directory with `config.json`,
`processor_config.json`, `tokenizer.json` and `model.safetensors`, such as
the nano or 2B model. `language` is one the model lists, or a tag such as
`en-US` that names one; unset, a model that can detects it. Each element
loads its own copy of the model.

The element transcribes overlapping windows of the audio, stitches them so
that each word is committed once, groups the words into cues and covers
silence with GAP events. With `chunk-duration=0` it transcribes the
whole recording at EOS instead. Each window posts a `coheretranscriber`
element message with its timing, words and cues.

- **Live sources.** Put a `queue` before the element: transcription runs on
  the streaming thread. A cue goes out once its words have settled, which
  takes longer than transcribing them; `latency=0` reports the longest
  wait, 30 s with the defaults. Shorter `chunk-duration`, `holdback` and
  `agreement` give earlier cues, as long as each window still finishes
  within a chunk.
- **Threads.** On Linux, `threads` sets libtorch's threads for the whole
  process; also set `OMP_NUM_THREADS` to the same count, or libtorch uses
  more. MLX ignores `threads`.
- **Chinese and Japanese.** Cues are written without spaces. The model's
  word timing leaves out punctuation and some characters, so cues lack
  them too.

### Properties

| Property | Default | Meaning |
| --- | --- | --- |
| `model-dir` | unset (required) | the model directory |
| `language` | empty (detect) | a language the model lists, or a tag such as `en-US` (read back as set) |
| `language-code` | empty (detect) | the same setting, under the name `transcriberbin` sets |
| `threads` | 0 (libtorch's choice) | libtorch's threads for the process (Linux) |
| `chunk-duration` | 5000 | ms of new audio per window; 0 transcribes at EOS |
| `context-duration` | 10000 | ms of committed audio repeated before each window |
| `holdback` | 2000 | ms before a window's end where words wait for the next window |
| `agreement` | 5000 | ms before the commit point where words wait for a second, identical transcription, and silence for a second window |
| `max-word-rate` | 10 | words per second above which a cue of two or more words is dropped; 0 keeps every cue |
| `latency` | 0 (automatic) | ms added to LATENCY queries |

All properties can change only in the NULL and READY states.

## Example

Subtitles for a recording:

```sh
GST_PLUGIN_PATH="$PWD/target/release" gst-launch-1.0 -q \
  filesrc location=in.wav \
  ! decodebin3 \
  ! audioconvert \
  ! audioresample \
  ! coheretranscriber model-dir=models/nano language=en \
  ! srtenc \
  ! fdsink > in.srt
```

## Development

```sh
cargo test -p gst-plugin-cohere --all-targets
```

The tests use a fake model and need no `--cfg cohere`.
