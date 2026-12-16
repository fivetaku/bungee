English | [한국어](README.ko.md)

# bungee (번지)

<p align="center">
  <img src="assets/bungee-hero.png" alt="bungee" width="380">
</p>

> **Skydive jumps onto your screen. Claude Code holds the cord.**

> [!NOTE]
> **Coming soon.** bungee is under active development. Code and install instructions will land here when the first release is ready.

`bungee` is a Claude Code plugin that connects OpenAI Skydive, a realtime computer-use session, to Claude Code. Skydive does the fast, live work on your Mac screen. Claude Code stays on the other end of the cord: it decides when to jump, limits what the session may touch, stops it, and pulls back the result.

## What it will do

- **Claude Code in charge.** Claude Code starts the session with a task, sets the time limit and screen region, and gets a structured result back.
- **Watch first.** Sessions only look at the screen by default. Clicking and typing require an explicit opt-in.
- **You can always grab the wheel.** Touch your mouse or keyboard during a live session and it stops at once, releasing every held key and button.
- **One native binary.** A single macOS app written in Rust streams the screen with the hardware H.264 encoder and sends input directly. No headless browser, no helper scripts.

## Status

- Connecting to the realtime server and delivering a task: working.
- Receiving and running the model's actions: in progress.
- macOS only (Apple Silicon and Intel).

## Notice

bungee is an unofficial project and is not affiliated with or endorsed by OpenAI or Anthropic. Sessions use your own signed-in account and count toward its usage limits.

## License

MIT
