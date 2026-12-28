# 11 — Assets

## Media

None. Verity has no bundled textures, sounds, fonts, or UI media.

## Models (downloaded, not bundled)

- **sherpa-onnx runtime** (linux x86_64 static) v2.0.3, from
  `github.com/k2-fsa/sherpa-onnx/releases` — installed on first voice use into
  `~/verity/models/voice/bin/sherpa-onnx-offline`.
- **sherpa-onnx Whisper int8** `tiny` (default) / `base` — installed into
  `~/verity/models/voice/sherpa-onnx-whisper-<size>/`.
- Redistribution: fetched at runtime by the user; not committed or shipped.

## External renderers

- **BallsMaker** (`github.com/Coobyk/ballsmaker`, MIT-style pfp crate) renders
  the Rust avatars. The Blood port does not embed it; `pfp.blood` generates a
  deterministic identicon PNG (own encoder). Recorded in `PARITY.md`.

## Web fonts / icons

The Blood web dashboard is plain HTML/CSS with no external assets.
