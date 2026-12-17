---
name: bungee
description: 'Delegate explicit tasks to the running official Skydive app via bungee app status / app send. Separate direct mode runs no-input connection checks or live UI manipulation tasks with ScreenCaptureKit + VideoToolbox H.264 Level 3.1 + in-process CGEvent injection + physical user takeover safety. Korean triggers: "/bungee", "번지로 해줘", "번지 점검", "번지 실행", "스카이다이브로 해줘". English triggers: "/bungee", "bungee run", "bungee doctor", "observe screen with bungee".'
---

# bungee (번지) — Realtime macOS Computer-Use Controller

## Official Skydive app — task delegation

For ordinary explicit task delegation or `app send <task>`, use only the app commands in `${CLAUDE_PLUGIN_ROOT}/bin/bungee`. Never substitute a temporary script, direct UI manipulation or a direct session. A question or a request to draft guidance is not permission to execute.

0. Organize the delegation first: goal, scope and limits, guidance, and completion evidence (for example file name, contents, slide count). Delegate only through the bungee CLI.
1. Check `bin/bungee app status --json` from the plugin root. For `app status`, report readiness and stop. Exactly one official Skydive instance must already be running on the unlocked Mac. The CLI does not launch it. The CLI host needs Accessibility (손쉬운 사용). Skydive requires its own permissions and sign-in, not bungee's Screen Recording permission, Codex token or `doctor --json` check. Keep the app's active state and focus on the Mac separate from the SSH or terminal session you are working in.
   - For a task that creates a file, check the destination first: `bin/bungee app status --save-to "$HOME/Downloads/Busan-3days.pptx" --json`. In `save_target`, confirm the path, that it is local (non-iCloud), `writable`, and whether it `exists`. For local-only output require `available: true`; never assume Desktop is local. With no destination given, recommend a confirmed local Downloads path whose name does not collide with an existing file.
2. Stop if not ready or if any draft exists, even if its text matches. Never overwrite it or auto-submit a risky existing draft. Only when the user explicitly requests execution, combine the goal, guidance and limits into one UTF-8 line. Pass it as data on stdin to `bin/bungee app send --stdin --json` exactly once, never as shell code or a positional argument, the CLI waits briefly for stable state before pressing Return. Never retry on `busy`, `blocked`, `unknown` or `unconfirmed`.
3. The CLI reads the official app's single local task database for a matching entry. `submitted` with `task_id` confirms receipt only, not completion. For `unconfirmed`, report that receipt is uncertain and never retry automatically. Do not continue into the direct workflow.
4. Track progress with `bin/bungee app status --task-id 17 --json` (17 is an example; use the reported `task_id`), reading `task_state` and `reason`. `done` means the task ended, not that it succeeded; verify the file name, contents, slide count and other agreed evidence separately.
5. Known quirk: PowerPoint has been minimized with ⌘M on macOS during a task. Guide Skydive to use Home > New Slide instead; never manipulate the target app yourself.

## Direct mode — separate from app delegation

Use `run` and `observe` only for direct sessions. An idle exit, `sigint` or a failed command is never a success. No arguments or `doctor` means direct preflight only. `auth` and `probe` are separate direct diagnostics, not app checks.

In direct mode, `bungee` is a single-process macOS Rust binary (`${CLAUDE_PLUGIN_ROOT}/bin/bungee`) that streams hardware-encoded H.264 video (ScreenCaptureKit → VideoToolbox Level 3.1) over WebRTC and executes commands in-process via macOS `CGEvent`, with automatic physical-user-takeover abort (`CGEventTap`) and reverse-order release of all held keys/buttons.

### Direct session safety rules

1. **Default is observe-only (`--mode observe`)**: Never pass `--live-input` or `--mode live` unless the user explicitly asked to click/type/interact on screen, or confirmed via `AskUserQuestion`.
2. **Physical takeover always wins**: During `--live-input`, any physical mouse click, mouse move (`> 10 pt`), or keypress immediately cancels in-flight actions, releases held keys/buttons in reverse order, and exits with code `5`.
3. **Never inspect or print tokens**: Credentials come from `BUNGEE_ACCESS_TOKEN`, `~/.codex/auth.json`, or read-only `codex app-server`. Never echo raw tokens or pass them on the command line.
4. **Understand the account & usage boundary**: Live sessions authenticate with the user's Codex OAuth session and share Codex usage limits. Keep `--timeout` bounded (default `35s`) so idle sessions do not drain quota.

## Direct session workflow

### Step 1 — Preflight (`doctor`)
On first use, explain the two permissions in the user's language before running a task. For Korean users start in Korean: “화면을 보려면 화면 기록 권한이 필요해요. 직접 클릭하거나 입력할 때만 손쉬운 사용 권한도 필요해요.” Run this check before observation or control, from the same host and path as the task:
```bash
"${CLAUDE_PLUGIN_ROOT}/bin/bungee" doctor --json
```
- `ok: true` (exit `0`) covers Screen Recording, VideoToolbox H.264 L3.1, a display and OAuth. Observation and dry-run do not require Accessibility, even if `next` mentions it.
- `live_ready: true` additionally requires `accessibility: true`. This is not consent. If false, block live input; do not silently substitute another task.
- `screen_locked: true` blocks both modes (exit `3`). Wait for the user to unlock the Mac before either mode.
- `ok: false` (exit `3`): stop. Explain the relevant `next` items in the user's language, distinguishing auth, encoder and display failures from missing permissions. Never retry in a loop or bypass a denial.

When a required permission is missing, walk the user through these steps in their language; never change settings for them:

1. Open Apple menu > 시스템 설정 (System Settings) > 개인정보 보호 및 보안 (Privacy & Security).
2. For `screen_recording: false`, choose 화면 및 시스템 오디오 녹음 (Screen & System Audio Recording), formerly 화면 기록 (Screen Recording). Allow screen capture, not just audio. For explicit live control only, if `accessibility: false`, also choose 손쉬운 사용 (Accessibility).
3. In each required list, enable the host app that launched bungee (Terminal or the IDE for its integrated terminal), not the target app. If absent, add the host with `+`. Over SSH, check the SSH service (e.g. `sshd`) on the Mac running bungee, not Terminal in the local GUI session.
4. Ask the user to save work, fully quit the host app (⌘Q) and reopen it, or reconnect if using SSH. After that change, recheck `doctor --json` once from the same host and launch path. If still blocked, report the failed checks and stop.

### Step 2 — Choose Mode & Bounds
- Connection check without OS input: `--mode observe` (default, OS input driver is never initialized). The model cannot answer questions in this mode: it usually hangs up at once without drawing anything, so report only whether the session connected, streamed video and ended cleanly. Never present it as a screen description.
- Connection/video test without OS input: `--mode dry-run`.
- Real UI interaction (requires explicit user intent/approval): `--live-input`.
- Narrow scope whenever possible with `--display <id>` or `--region x,y,w,h` and keep `--timeout 35` (or shorter for simple actions).

### Step 3 — Run Single-Shot Task
```bash
"${CLAUDE_PLUGIN_ROOT}/bin/bungee" run "<clear task prompt>" \
  --mode observe \
  --fps 10 \
  --timeout 35 \
  --final-screenshot /tmp/bungee-final.png \
  --json
```
Replace `--mode observe` with `--live-input` ONLY when `live_ready: true` and the user explicitly requested or approved this action. Add `--trace /tmp/bungee-trace.jsonl` (written with mode `0600`) when debugging.

### Step 4 — Report & Visually Verify
- Parse the stdout JSON (`status`, `exit_reason`, `reply_text`, `commands`, `video`, `duration_ms`, `final_screenshot`).
- If `--final-screenshot` was produced and the result needs visual confirmation, read the saved PNG file with `Read` before claiming success.
- Exit codes:
  - `0`: completed cleanly (`model_hangup` or normal close)
  - `1`: runtime/protocol/command failure
  - `2`: invalid CLI argument or config
  - `3`: missing permission or auth error
  - `4`: session timeout or frame delivery stall
  - `6`: incomplete (idle); check evidence, do not assume completion.
  - `130`: interrupted; do not retry automatically.
  - `5`: safety check blocked or physical user takeover. Stop and report; never retry after a safety stop, takeover or user cancellation.
