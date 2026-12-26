# Changelog

## 0.1.1 — 2026-12-27
- First-run setup no longer loads Python files from your working folder. `setup.sh` starts Python with `-I -X utf8`, so a `json.py` there is ignored.

## 0.1.0 — 2026-12-17
- `/bungee` delegates tasks to the running official Skydive app (`app status`, `app send`): checks the app is ready and the save path is local, submits the instruction once, and confirms the app accepted it as a new task.
- Launcher downloads the release binary for your Mac and verifies its SHA256 before running.
- Direct mode: the end-of-task hangup request is appended to the task text, so sessions close on their own when the work is done; the model is told that results already on screen are not its own.
- Direct mode: `--mode observe` is a no-input connection check; the model does not answer questions in this mode.
- Direct mode: lock-screen detection, software H.264 fallback, `--final-screenshot` also saved for incomplete runs.
- Initial Rust workspace (`bungee-protocol`, `bungee-input`, `bungee-capture`, `bungee-rtc`, `bungee-cli`) and Claude Code plugin package (`bungee`).
- In-process macOS `CGEvent` injection with modifier propagation, Unicode typing, reverse-order held release, and passive `CGEventTap` physical takeover detection.
- Zero-copy `ScreenCaptureKit` → `VideoToolbox` H.264 Constrained Baseline Level 3.1 hardware encoding with ultrawide macroblock solver and drop-oldest mailbox.
- Sans-IO `str0m` WebRTC client with pre-negotiated DataChannel `id=0`, hardened HTTPS/loopback signaling, and decoupled media/control session loop.
