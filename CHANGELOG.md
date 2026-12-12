# Changelog

All notable changes to byok-stt are documented here.
Format loosely follows [Keep a Changelog](https://keepachangelog.com/); versions follow [SemVer](https://semver.org/).

## [Unreleased]

## [0.1.6] - 2026-12-13

### Added
- Retry after a failed transcription: the take is kept in memory and
  "Retry transcription" appears in the tray and bubble menus for 10 minutes,
  or until you dictate again. Useful after fixing the API key or the network.
- Audio is uploaded as 16 kHz mono instead of the microphone's native
  format: 6x smaller (a 120 s take is 3.8 MB instead of 23 MB, well under
  the 25 MB multipart cap) and faster to send.

### Changed
- A slow model no longer ends in a 60 s failure. While the first request is
  unanswered, a second one is sent after 8 s (the fallback model when one is
  configured) and a third after 16 s; the first answer wins. The overall
  budget is 62 s, just past OpenRouter's own 60 s upstream timeout.
- Failure balloons say what was observed: could not connect, the audio was
  sent but the model gave no answer within 62 s, DNS lookup failed, or the
  server's HTTP error. The previous text blamed the network for every
  timeout.
- `log.txt` records every attempt with its phases (connect / upload / wait),
  the model, the audio length and the upload size.

### Fixed
- The fallback request was sent with the primary model's API key even when a
  separate fallback key was configured, so a fallback on another provider
  always failed with HTTP 401.
- Settings: several labels did not fit their controls and were cut off: the
  zh-HK "API 基底網址" and "後備 API 金鑰", the English "Fallback provider",
  "Fallback base URL" and "Fallback API key", and the English always-visible
  checkbox. The label column is 104 px instead of 84.
- Settings: the masked API key fields cut off every key longer than 70
  characters (an OpenRouter key has 73), so the end of a pasted key could not
  be seen. The window is 564 px wide instead of 480 and shows keys of up to 83
  characters in full.

## [0.1.5] - 2026-11-20

### Added
- Configurable fallback model: when the primary model fails with a
  retryable error (network failure, 429, 5xx), the request is retried once
  against a fallback model (Settings: 後備模型 / 後備端點 / 後備 API 金鑰 —
  empty endpoint/key inherit the primary's). A balloon notes which model
  produced the text.
- Toggle mode (Settings checkbox): tap the hotkey to start recording and
  tap again to stop and paste; Esc cancels the take. Hold-to-talk remains
  the default.

### Fixed
- Toggle mode no longer flaps while the hotkey is held: Windows auto-repeat
  re-sends the keydown (~30 Hz) and every repeat event toggled the session,
  producing start/stop storms, "no audio captured" error balloons and a
  flashing tray icon. Sessions now toggle only on fresh key-down
  transitions; repeats are ignored.
- Takes shorter than the 300 ms minimum are silently ignored even when no
  audio callback has fired yet; the "no audio captured" balloon is now
  reserved for recordings that were long enough but captured nothing (mic
  problem).
- log.txt rotation actually works: the tail-keep ran on the append-only log
  handle, where read/truncate access is denied, so the 1 MB cap never
  applied (one log had grown to 3.3 MB). Rotation now uses a temporary
  read+write handle.

## [0.1.4] - 2026-10-09

### Added
- UI localization: Traditional Chinese (Hong Kong) interface — settings
  window, tray menu, balloons and error messages. Chosen automatically from
  the Windows UI language (any Chinese locale), or set `"ui_lang"` in
  config.json to `"en"` / `"zh-hk"`.
- Language switcher in Settings (介面語言): Auto (follow Windows) /
  English / 繁體中文（香港）; applies to the tray immediately after saving.

### Changed
- First-press responsiveness after boot or long idle: the default microphone
  is resolved once at app launch (`prewarm`) instead of on every hotkey
  press, and the process opts out of Windows power throttling (EcoQoS) so an
  idle tray app is never slowed down before the first dictation.
- log.txt is capped at 1 MB (keeps the newest 64 KB on rotation) instead of
  growing forever.
- Panics are written to log.txt (a tray app has no stderr), together with a
  version line at startup.
- CI now enforces `cargo fmt --check`, `clippy -D warnings` and tests on
  every push/PR; the codebase is clippy-clean.

### Fixed
- Garbled text (e.g. 模型 label showing random characters) in the settings
  window: a helper returned a pointer into a buffer it dropped on return;
  the buffer is now owned by the control-creation call itself.
- A config.json missing a single field no longer resets every setting
  (including the API key) to defaults — `model` now has a fallback too.
- Win+S (and other Win combinations) leaking to Windows while holding the
  dictation hotkey: the keyboard hook thread no longer stalls past the OS
  hook timeout, so the OS never silently bypasses the hook.
- Dictation no longer clobbers the clipboard: the previous text content is
  restored ~0.8 s after the paste (only if nothing else used the clipboard
  meanwhile).

## [0.1.3] - 2026-09-15

### Added
- First-run onboarding: launching without an API key opens Settings automatically with a welcome hint, instead of failing only after the first dictation.
- Transcription prompt (optional): a style hint sent with every request — honored as the Whisper `prompt` field by OpenAI, Groq and self-hosted endpoints, and as a style instruction for chat audio models. Settings warns when the selected combination cannot honor it (OpenRouter transcription models currently ignore `prompt`).
- Qwen ASR: `qwen/qwen3-asr-1.7b` added to the OpenRouter model suggestions.
- Traditional Chinese output (optional): converts simplified results to traditional before pasting. Embeds OpenCC (Apache-2.0) phrase + character data, so ambiguous characters resolve by context (头发→頭髮, 出发→出發). No external files needed.
- Start with Windows (optional): per-user autostart entry (HKCU Run), toggled in Settings. No admin required.
- Full Traditional Chinese and Simplified Chinese READMEs.

### Fixed
- Models named `*-asr` (e.g. `qwen/qwen3-asr-1.7b`) are routed to `/audio/transcriptions` instead of `chat/completions` — OpenRouter rejects the latter with HTTP 400.
- The indicator bubble can no longer be covered by later shell surfaces (Start menu, search, IME flyouts): its TOPMOST z-order is re-asserted on every state change and every ~2 s.

### Changed
- Prompt field is a 3-line editor with a vertical scrollbar.
- Settings screenshot moved next to its Quick-start step; indicator-bubble image captioned.

## [0.1.2] - 2026-09-13

### Added
- Provider presets: OpenRouter, OpenAI, Groq, Google Gemini, Mistral, ElevenLabs + Custom (editable base URL and model).
- Configurable hotkey (modifier + key) with per-OS defaults; max recording length (5–3600 s) with a watchdog.
- Draggable always-on indicator bubble (optional); tray left-click toggles recording; right-click menus.
- Single-instance handoff and automatic release of stuck modifier keys before pasting.
- Exe icon embedded at build time; `scripts/install.ps1` (per-user install + Start Menu shortcut).

### Changed
- Statically linked CRT — the released exe runs on clean Windows with zero runtime dependencies.
- GitHub Actions release workflow builds and attaches the zip on tag push.

## [0.1.1] - 2026-09-13

### Added
- Release automation via GitHub Actions (tag push → Windows build → zip → GitHub Release).

## [0.1.0] - 2026-09-13

### Added
- Initial release: hold-the-hotkey push-to-talk dictation for Windows (BYOK).
- OpenAI-compatible speech-to-text via `/audio/transcriptions` (file models) or `chat/completions` (inline audio).
- Text pasted into the focused window and copied to the clipboard.
- System tray icon with state colors, settings window with persistent config, and an on-screen indicator bubble (recording / transcribing states).
