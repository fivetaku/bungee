[English](README.md) | [한국어](README.ko.md) | 中文 | [日本語](README.ja.md) | [Español](README.es.md)

# bungee (번지)

<p align="center">
  <img src="assets/bungee-hero.png" alt="bungee" width="320">
</p>

> **在 Claude Code 里说一句话，就能把 Mac 上的操作交给官方 Skydive 应用去做。**

bungee（번지，读作“bun-ji”）是 Claude Code 与官方 Skydive 应用之间的一根“保险绳”。你只要说出想做的事，比如“打开计算器算一下 42 * 17”，Claude 会先把目标、范围、限制和完成凭证整理成一条清楚的指令，再通过 bungee CLI 交给正在运行的 Skydive 应用。Claude 不会自己去点你的屏幕，也不会换别的办法绕过去。

[快速开始](#快速开始) • [日常示例](#日常示例) • [工作方式](#工作方式) • [注意事项](#注意事项) • [系统要求](#系统要求) • [高级：直连模式（实验性）](#高级直连模式实验性)

---

## 快速开始

### 1. 添加插件市场

```
/plugin marketplace add https://github.com/fivetaku/gptaku_plugins.git
```

### 2. 安装

```
/plugin install bungee@gptaku-plugins
```

### 3. 重启 Claude Code

（新命令只有在重启后才会注册。）

### 4. 检查是否就绪

```
/bungee app status
```

该命令只报告 Skydive 是否可以接收任务，不会发送任何内容。

### 5. 委托任务

```
/bungee 打开计算器，算出 42 * 17，并把结果留在屏幕上
```

---

## 日常示例

- “打开计算器，算出 42 * 17，把结果留在屏幕上。”
- “做一份 3 天釜山行程的演示文稿，保存到下载文件夹，文件名 Busan-3days.pptx。”
- “整理桌面上的会议记录，把需要跟进的事项列成一页。”

如果只是问“这个怎么用”或“帮我写一条指令草稿”，Claude 只会回答或写草稿，不会发送。只有你明确要求执行时才会发送。

---

## 工作方式

```
“把这件事交给 Skydive”
  → 整理指令：目标、范围与限制、提示、完成凭证（文件名、内容、幻灯片页数等）
  → app status 检查：Skydive 是否就绪、输入框里是否有草稿
  → （若会生成文件）app status --save-to 检查保存位置
  → app send --stdin --json 只发送一次
  → app status --task-id 查看进度
  → 单独核对结果
```

- 发送前运行 `bin/bungee app status --json`。如果没有就绪，或输入框里已有草稿，就会停下；不会覆盖草稿，也不会自动提交已有的草稿，即使内容相同。
- 指令是一行 UTF-8 文本（最多 4096 字节），通过标准输入传入：

  ```bash
  printf '%s\n' '打开计算器，算出 42 * 17，并把结果留在屏幕上。' | bin/bungee app send --stdin --json
  ```

- 如果任务会生成文件，先确认保存位置。桌面可能与 iCloud 同步，所以应选择在 `save_target` 中显示为本地且 `available: true` 的路径。该检查无法识别所有第三方同步工具。

  ```bash
  bin/bungee app status --save-to "$HOME/Downloads/Busan-3days.pptx" --json
  ```

- `submitted` 和 `task_id` 只表示已接收，不代表已完成。查看进度：

  ```bash
  bin/bungee app status --task-id 17 --json
  ```

  这里的 17 只是示例，请使用实际返回的 `task_id`。
- `done` 只表示任务结束，不表示成功。文件名、内容、幻灯片页数等要另行核对。
- 返回 `busy`、`blocked`、`unknown`、`unconfirmed`（是否已接收无法确定）时，不会自动重新发送。

---

## 注意事项

**需要官方 Skydive 应用。** bungee 只是 Claude Code 与该应用之间的桥梁，它不会替你启动应用。使用前请确认：Mac 已解锁，且只运行了一个官方 Skydive 应用，并且已登录。

**权限分两处。** 运行 CLI 的宿主应用（终端或 IDE）需要“辅助功能”权限，具体设置请按 Claude 的提示操作。Skydive 自己所需的权限，也要在应用里单独允许。委托模式不使用 bungee 的屏幕录制权限。

**会消耗使用额度，并涉及你的屏幕内容。** 委托的任务会占用你在 Skydive 中的使用额度。Skydive 在执行时会操作并读取屏幕上的内容，所以在委托前请关闭不想让它看到的窗口，涉及个人信息的内容尤其要注意。

**结果必须另行核对。** bungee 只能说明“已接收”和“已结束”。成果是否正确，请你或 Claude 对照约定的完成凭证来检查。

**不要重复发送。** 无法确认是否已接收时，先在 Skydive 应用里查看，不要再发一次。

---

## 系统要求

- [Claude Code](https://docs.anthropic.com/claude-code) CLI
- macOS（Apple Silicon 或 Intel）。两种架构的二进制都在发布流程的目标范围内，但尚未在所有机器上验证。
- 官方 Skydive 应用，已登录并已授权
- 首次运行时，CLI 会按版本从 GitHub Releases 获取二进制，核对 SHA256 后保存到 `~/.bungee/bin`。如果不希望自动下载，请设置 `BUNGEE_NO_DOWNLOAD=1`，并用 `BUNGEE_BIN` 指向自己构建的二进制。
- 从源码构建开发版需要 Rust、Swift 和 Xcode：

  ```bash
  cargo build --manifest-path rust/Cargo.toml --release
  ```

---

## 高级：直连模式（实验性）

除了委托给 Skydive，bungee 还自带一条独立的直连路径：不做任何输入的连接检查（`run`、`observe`、`doctor`、`auth`、`probe`），也可以在你明确指示时真正操作鼠标和键盘。这条路径不经过官方应用，属于高级功能，仍在实验阶段，请先读完 [DISCLAIMER.md](DISCLAIMER.md) 再使用。

- 默认只观察，不发送任何系统输入。只有明确加上 `--live-input` 才会真正点击和输入。
- 使用前需要“屏幕录制”权限；要真正点击或输入，还需要“辅助功能”权限。授予权限不等于同意操作。
- 它使用本机的 Codex OAuth 会话，并与 Codex 共用使用额度。请务必限制 `--timeout`。
- 操作过程中你只要碰一下鼠标或键盘，或连按两次 Esc，就会立即中止，且不会自动重试。

日常使用推荐前面的“委托给 Skydive”流程。

---

## 许可证

MIT，详见 [LICENSE](LICENSE) 和 [DISCLAIMER.md](DISCLAIMER.md)。bungee 是独立的非官方工具，与 Skydive 的开发方没有隶属关系。

---

<div align="center">

**说一句话就行，剩下的交给 bungee。**

</div>
