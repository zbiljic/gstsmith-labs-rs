# transcription

The shared half of speech-to-text elements that transcribe rolling windows:
16 kHz mono F32LE in, `text/x-raw,format=utf8` cues out. A `Runner` buffers
the audio, runs a loaded `Transcriber` on overlapping windows (or on a
model's own stream), commits each word once with the `Stitcher`, groups the
words into cues on the input's timeline, and pushes them with GAP events
through silence. An element owns a `Runner`, forwards its pads' functions
to it, and hands it a transcriber and a `Config` when it starts.
