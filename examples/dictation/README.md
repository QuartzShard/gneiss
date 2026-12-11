# Dictation

A gneiss app turning speech into text (`src/main.rs`). Select opens the
firmware's dictation screen; the transcription, or why there isn't one,
replaces the text on screen. Build with `cargo gneiss build emery`.

The watch records, and the phone transcribes, so dictation needs a connected
phone whose Pebble app supports it. Watches without a microphone don't have
`gneiss::dictation`.
