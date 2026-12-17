English | [한국어](README.ko.md) | [中文](README.zh.md) | [日本語](README.ja.md) | [Español](README.es.md)

# bungee (번지)

<p align="center">
  <img src="assets/bungee-hero.png" alt="bungee" width="320">
</p>

> **Skydive jumps onto your screen. Claude Code holds the cord.**

Skydive is a desktop app for the Mac that works on your screen for you: it opens apps, clicks, types, and builds files. To use it you normally switch to the app, type out the request, and keep an eye on it. bungee lets you hand the task over without leaving Claude Code. Say "ask Skydive to make a 3-day Busan trip deck and save it in Downloads", and Claude first sorts out the goal, the limits, and how you will know it is done. It checks that the app is ready and that the save location is a local folder, sends the instruction to the running official Skydive app, and then checks the result with you.

[Quick Start](#quick-start) • [Why bungee](#why-bungee) • [How It Works](#how-it-works) • [Commands](#commands) • [Good to Know](#good-to-know) • [Requirements](#requirements) • [Advanced: direct sessions](#advanced-direct-sessions-experimental)

---

## Quick Start

### 1. Add the marketplace

```
/plugin marketplace add https://github.com/fivetaku/gptaku_plugins.git
```

### 2. Install

```
/plugin install bungee@gptaku-plugins
```

### 3. Restart Claude Code

(New commands register only after a restart.)

### 4. Get the official Skydive app ready

Open the official Skydive app on your Mac, sign in, and grant the permissions the app asks for. Keep exactly one copy running and keep the Mac unlocked. bungee does not launch the app for you.

### 5. Check readiness

```
/bungee app status
```

### 6. Delegate

```
/bungee open Calculator and compute 42 * 17, and leave the result on screen
```

You can also just say it:

- "Ask Skydive to put together a 3-day Busan trip deck and save it in Downloads"
- "Have Skydive rename the files on my Desktop by date"
- "Is the Skydive task I sent done yet?"

Questions such as "how do I use bungee?" and requests such as "draft an instruction for Skydive" never send anything. Claude sends only when you clearly ask it to run the task.

---

## Why bungee

**The brief is written before it is sent.** Claude turns a loose request into one instruction with a goal, scope and limits, guidance, and completion evidence (file name, contents, slide count). You do not have to remember what to specify.

**The save location is checked first.** If the task creates a file, bungee checks that the path is writable, whether the file already exists, and whether the folder is local rather than iCloud. If you name no destination, it suggests a local Downloads path with a name that does not collide.

**It does not step on your unfinished text.** If the app is busy or its input box already holds a draft, bungee stops. It never overwrites a draft or submits an old one for you, even when the text looks the same.

**It never claims more than it knows.** "Received" and "finished" are different statements, and "finished" is different from "succeeded". bungee reports each separately and never retries on its own when the receipt is uncertain.

---

## How It Works

```
"Ask Skydive to ~"
  → Organize the brief: goal, scope and limits, guidance, completion evidence
  → app status: is exactly one official app running, unlocked, with no draft?
  → (file tasks) check the save location
  → app send: one UTF-8 line on stdin, once
  → Confirm receipt by reading the official app's local task record (task_id)
  → app status --task-id: follow progress, then verify the result yourself
```

`submitted` with a `task_id` means the app received the task, not that it is done. `busy`, `blocked`, `unknown`, and `unconfirmed` (receipt uncertain) are never retried automatically. `done` only means the task ended; the file name, contents, and slide count are checked separately.

---

## Commands

| Command | Description |
|---------|-------------|
| `/bungee <task to delegate>` | Organize the brief → check the app → send once → report receipt |
| `/bungee app status` | Is the official app ready? Reports only, sends nothing |
| `/bungee app send <instruction>` | Send an instruction you have already written |
| `/bungee app status --task-id <n>` | Follow the progress of a received task |

Direct-session commands (`run`, `observe`, `doctor`, `auth`, `probe`) are covered under [Advanced](#advanced-direct-sessions-experimental).

---

## Good to Know

**Only the official Skydive app is used for ordinary delegation.** Claude does not take over your screen itself, write stand-in scripts, or switch to a direct session when something goes wrong. If a step cannot be completed, it stops and tells you why.

**Permissions belong to different apps.** The app you launched Claude Code from (Terminal or your IDE) needs macOS Accessibility. Skydive has its own permissions and its own sign-in. The Mac must be unlocked. If you are connected over SSH, whether the app is in front on the Mac is separate from your terminal session.

**Usage and privacy.** The instruction is delivered to the app on your Mac and handled under that app's own account, usage limits, and terms; check those in the app. Do not put passwords, card numbers, or other secrets into an instruction. bungee reads only the official app's local task record to confirm receipt.

**Review what it makes.** `done` does not mean correct. Open the file and check it.

**A known quirk.** In a PowerPoint task, the window has been minimized with ⌘M. Tell Skydive to use Home > New Slide instead.

**Instruction size.** The CLI accepts one non-empty UTF-8 line of at most 4096 bytes. Korean text takes about 3 bytes per character, so keep it short, or split large jobs.

**This is an unofficial tool.** See [DISCLAIMER.md](DISCLAIMER.md).

---

## Requirements

- [Claude Code](https://docs.anthropic.com/claude-code)
- macOS on Apple Silicon or Intel
- The official Skydive app, signed in and running on an unlocked Mac

### The bungee binary

The plugin ships with a small launcher. The distribution is designed so that the first CLI run after installation downloads the binary for your Mac (Apple Silicon or Intel) from this version's GitHub Release, verifies its SHA-256, and stores it under `~/.bungee/bin`. This download path has not been verified end to end yet, and the current launcher does not perform it. Until it ships, build the binary yourself (see below).

- `BUNGEE_NO_DOWNLOAD=1` turns downloading off.
- `BUNGEE_BIN=/path/to/bungee` uses a binary you provide.

For a development build you need Rust, plus Swift and Xcode for the app bridge:

```bash
cargo build --manifest-path rust/Cargo.toml --release
```

---

## Advanced: direct sessions (experimental)

Besides the official app, bungee has a separate direct path that watches the screen or controls it through its own realtime connection. It is for people who want to try it deliberately, and nothing in ordinary delegation falls back to it.

| Command | What it does |
|---------|--------------|
| `/bungee doctor` | Checks permissions, display, encoder, and credentials. Starts nothing |
| `/bungee observe` | Checks the direct session and screen stream with no input. It does not answer questions about the screen |
| `/bungee run <instruction> --live-input` | Real mouse and keyboard input. Only when you explicitly ask for it |

- **Observe-only by default.** Real input needs `--live-input` or `--mode live` on the command line.
- **Permissions.** Screen & System Audio Recording is needed to see the screen. Accessibility is needed only for real input. Enable them for the app that launched bungee, not for the app being controlled. Granting a permission is not consent to act.
- **Physical takeover stops it.** If you touch the mouse or keyboard, or press Esc twice, bungee cancels the action, releases held keys and buttons, and exits with code `5`. Never retry after a takeover or an abort.
- **Exit codes matter.** Waiting without a confirmed finish (`6`), an interrupt (`130`), or a failed command is not a success. `3` means a failed readiness check; read `next` and stop.
- **Account and usage.** Direct sessions use your local Codex sign-in and share its usage limits. Always bound `--timeout`. The risks are in [DISCLAIMER.md](DISCLAIMER.md).
- **Screen contents leave your Mac.** Direct sessions stream your screen to a remote service. Close anything private first.

```bash
./bin/bungee doctor --json
./bin/bungee run "Which windows are open right now?" --json
```

---

## License

MIT. See [LICENSE](LICENSE) and [DISCLAIMER.md](DISCLAIMER.md). bungee is an unofficial tool and is not affiliated with Skydive or its maker.

---

<div align="center">

**Tell it what you need. bungee holds the cord.**

</div>
