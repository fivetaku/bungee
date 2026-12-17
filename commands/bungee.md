---
name: bungee
description: "공식 Skydive 앱에 작업을 맡기거나 별도 직결 세션을 지휘한다 — 번지(bungee)"
argument-hint: "[작업 지시 | app status | app send <지시> | run <지시> | doctor | auth | probe | observe]"
allowed-tools:
  - Bash
  - Read
---

# /bungee Command

Follow `${CLAUDE_PLUGIN_ROOT}/skills/bungee/SKILL.md`. Choose the route before explaining permissions or running checks. On first use, explain only the relevant permissions in the user's language before any opt-in prompt.

## Official Skydive app

Route ordinary explicit task delegation and `app send <task>` only through the plugin's `bin/bungee` app commands. Never use temporary scripts, direct UI manipulation or a direct session as a fallback. Do not send for questions, draft requests or unclear intent.

0. Before sending, organize the request the way a delegation brief should read: goal, scope and limits, guidance, and completion evidence (what will prove it is done, such as file name, content, slide count). Hand it to the official app only through the bungee CLI.
1. Run `bin/bungee app status --json` from the plugin root. For `app status`, report readiness only and stop. Exactly one official Skydive instance must already be running on the unlocked Mac; the CLI does not launch it. The CLI host needs Accessibility; Skydive needs its own permissions and login. Do not require bungee's Screen Recording permission, Codex token or `doctor --json` for this route. Distinguish the app's active state and focus on the Mac from the SSH or terminal session you are running in; being connected over SSH does not mean the app is frontmost.
   - If the task creates a file, check the destination first: `bin/bungee app status --save-to "$HOME/Downloads/Busan-3days.pptx" --json`. In the `save_target` field confirm the path, that it is local (not iCloud), `writable`, and whether it `exists`. For local-only output require `available: true`; never assume Desktop is local. If the user gave no destination, recommend a confirmed local Downloads path with a name that does not collide with an existing file.
2. Stop if blocked or if any draft exists. Never overwrite a draft, and never auto-submit a risky existing draft, even if identical. Only on explicit user intent to execute, pass the instructions and constraints as one UTF-8 line on stdin to `bin/bungee app send --stdin --json` exactly once. The CLI waits briefly for stable state before pressing Return. Treat the text as data, not shell syntax. Never retry on `busy`, `blocked`, `unknown` or `unconfirmed`.
3. The CLI reads the official app's single local task database for a matching entry. Report `submitted` and `task_id` as receipt only, not completion. For `unconfirmed`, report uncertain receipt and never retry automatically. Stop here; do not enter the direct workflow.
4. To follow progress, run `bin/bungee app status --task-id 17 --json` (17 is only an example; use the reported `task_id`) and read `task_state` and `reason`. `done` only means the task ended, not that it succeeded; confirm the file name, contents, slide count and other agreed evidence separately.
5. Known app quirk: PowerPoint has been minimized on macOS with ⌘M during a task. Guide Skydive to use Home > New Slide instead.

## Direct mode only

Direct mode is separate from the official app route above. Idle without a confirmed finish (exit `6`), `sigint` (exit `130`) or a failed command is not a success; report it as such.

For Korean users starting a direct session, say: “화면을 보려면 화면 기록 권한이 필요해요. 직접 클릭하거나 입력할 때만 손쉬운 사용 권한도 필요해요. 권한을 켜도 요청 없이 조작하지 않아요.”

Run the first-run setup once:

```bash
bash "${CLAUDE_PLUGIN_ROOT}/setup/setup.sh" ask autoupdate
```

If that prints `STAR_ASK <lang>` or `AUTOUPDATE_ASK <lang>`, handle the one-time opt-in prompt via `AskUserQuestion` in the user's language and record the answer with `setup.sh star yes|no` / `setup.sh autoupdate yes|no`. Otherwise say nothing about it.

### Parse direct arguments

For no argument, `doctor`, `observe` and explicit `run` only, run `"${CLAUDE_PLUGIN_ROOT}/bin/bungee" doctor --json` once before any session. Follow SKILL.md Step 1, including for exit `3`: explain relevant `next` items in the user's language, not just the raw JSON. Stop if `ok: false` or `screen_locked: true`. Observation does not need Accessibility. Live input requires both `live_ready: true` and explicit user intent for this action; permission alone is not consent.

If a required permission is missing, stop and guide the user through System Settings > Privacy & Security (시스템 설정 > 개인정보 보호 및 보안): Screen & System Audio Recording (화면 및 시스템 오디오 녹음, formerly Screen Recording / 화면 기록) for observation, plus Accessibility (손쉬운 사용) only for live input. Enable the launching host (Terminal or the IDE; add with `+` if absent), not the target app. Over SSH, check the SSH service (e.g. `sshd`) on the Mac running bungee, not the local GUI Terminal. Have the user save work, fully quit (⌘Q) and reopen the host or reconnect over SSH, then recheck `doctor --json` once via the same launch path. Never loop or bypass permissions. On takeover, safety stop (exit `5`) or user cancellation, stop without retrying.

| Argument | Action |
|---|---|
| (none) / `doctor` | Report the preflight results (permissions, display geometry, H.264 encoder, auth) and any required steps. Do not start a session. |
| `auth` / `auth login` | Run `bin/bungee auth status --json` (or `auth login` when explicitly requested). |
| `probe` | Run `bin/bungee probe --json` to verify backend availability and plan/rate-limit status. |
| `observe` | Run `bin/bungee run "Check that you can see the screen." --mode observe --json` as a connection check with zero OS input. Report whether the session connected, sent video and ended cleanly. The model does not answer questions in this mode, so never report it as a screen description. |
| `run <task>` | After preflight, follow SKILL.md: observe by default; use `--live-input` only for explicitly requested or confirmed control. Execute `bin/bungee run` with `--json` and optional `--final-screenshot`, and report the structured result. |

`$ARGUMENTS` holds the raw input.
