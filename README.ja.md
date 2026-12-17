[English](README.md) | [한국어](README.ko.md) | [中文](README.zh.md) | 日本語 | [Español](README.es.md)

# bungee (번지)

<p align="center">
  <img src="assets/bungee-hero.png" alt="bungee" width="320">
</p>

> **Claude Code に話しかけるだけで、Mac での操作を公式 Skydive アプリに任せられます。**

bungee（번지、「ポンジ」に近い読み）は、Claude Code と公式 Skydive アプリをつなぐ「命綱」です。「電卓を開いて 42 * 17 を計算して」と頼むと、Claude が目的・範囲・制限・完了の証拠を一つの分かりやすい指示にまとめ、bungee CLI を通して、起動中の Skydive アプリに渡します。Claude が自分で画面を操作したり、別の手段で代用したりすることはありません。

[クイックスタート](#クイックスタート) • [日常の使い方](#日常の使い方) • [仕組み](#仕組み) • [知っておくこと](#知っておくこと) • [動作要件](#動作要件) • [上級：直結モード（実験的）](#上級直結モード実験的)

---

## クイックスタート

### 1. マーケットプレイスを追加

```
/plugin marketplace add https://github.com/fivetaku/gptaku_plugins.git
```

### 2. インストール

```
/plugin install bungee@gptaku-plugins
```

### 3. Claude Code を再起動

（新しいコマンドは再起動後に登録されます。）

### 4. 準備状況を確認

```
/bungee app status
```

Skydive がタスクを受けられる状態かどうかを報告するだけで、何も送信しません。

### 5. 任せる

```
/bungee 電卓を開いて 42 * 17 を計算し、結果を画面に残して
```

---

## 日常の使い方

- 「電卓を開いて 42 * 17 を計算し、結果を画面に残して」
- 「釜山 3 日間の旅行プランのスライドを作って、ダウンロードフォルダに Busan-3days.pptx で保存して」
- 「デスクトップにある会議メモを整理して、あとで対応する項目を 1 枚にまとめて」

「使い方を教えて」「指示文の下書きだけ作って」と頼んだ場合は、説明や下書きだけで、送信はしません。実行をはっきり頼んだときだけ送ります。

---

## 仕組み

```
「これを Skydive に任せて」
  → 指示を整理：目的、範囲と制限、ヒント、完了の証拠（ファイル名・内容・スライド数など）
  → app status で確認：Skydive の準備状況と、入力欄に下書きがないか
  → （ファイルを作る場合）app status --save-to で保存先を確認
  → app send --stdin --json で 1 回だけ送信
  → app status --task-id で進み具合を確認
  → 結果を別途検証
```

- 送信前に `bin/bungee app status --json` を実行します。準備ができていない、または入力欄に下書きがあるときは止まります。下書きを上書きしたり、既存の下書きを自動で送信したりはしません（文面が同じでも同様です）。
- 指示は UTF-8 の 1 行（最大 4096 バイト）にして、標準入力で渡します。

  ```bash
  printf '%s\n' '電卓を開いて 42 * 17 を計算し、結果を画面に残して。' | bin/bungee app send --stdin --json
  ```

- ファイルを作る作業では、先に保存先を確認します。デスクトップは iCloud と同期されている場合があるため、`save_target` でローカルと表示され、`available: true` になっているパスを選びます。この確認ではサードパーティの同期ツールまでは判別できません。

  ```bash
  bin/bungee app status --save-to "$HOME/Downloads/Busan-3days.pptx" --json
  ```

- `submitted` と `task_id` は「受け付けた」という意味で、完了ではありません。進み具合は次で確認します。

  ```bash
  bin/bungee app status --task-id 17 --json
  ```

  17 は例です。実際に返ってきた `task_id` を使います。
- `done` は「終わった」という意味で、成功とは限りません。ファイル名・内容・スライド数などは別に確認します。
- `busy`、`blocked`、`unknown`、`unconfirmed`（受付が不明）の場合、自動で再送信しません。

---

## 知っておくこと

**公式 Skydive アプリが必要です。** bungee は Claude Code とそのアプリをつなぐだけで、アプリを起動してはくれません。Mac のロックが解除されていて、公式 Skydive アプリが 1 つだけ起動しており、ログイン済みであることを確認してください。

**権限は 2 か所です。** CLI を実行しているホストアプリ（ターミナルや IDE）には「アクセシビリティ」の許可が必要です。設定の手順は Claude の案内に従ってください。Skydive 自身が必要とする権限は、アプリ側で別に許可します。委託モードでは bungee の画面収録権限は使いません。

**利用枠と画面の内容に関わります。** 任せた作業は Skydive の利用枠を消費します。また Skydive は作業中に画面を見て操作するため、見られたくないウィンドウや個人情報が映る内容は、あらかじめ閉じておいてください。

**結果は別に確認してください。** bungee が伝えられるのは「受け付けた」「終わった」までです。成果物が正しいかどうかは、決めておいた完了の証拠と照らして、あなたか Claude が確かめます。

**再送信しないでください。** 受付が確認できないときは、送り直さずに Skydive アプリ側で状況を見てください。

---

## 動作要件

- [Claude Code](https://docs.anthropic.com/claude-code) CLI
- macOS（Apple Silicon または Intel）。どちらのバイナリもリリースの対象ですが、すべての環境での動作確認は済んでいません。
- 公式 Skydive アプリ（ログイン済みで、必要な権限を許可済み）
- 初回実行時、CLI はバージョンに合ったバイナリを GitHub Releases から取得し、SHA256 を確認してから `~/.bungee/bin` に保存します。自動ダウンロードを避けたい場合は `BUNGEE_NO_DOWNLOAD=1` を設定し、自分でビルドしたバイナリを `BUNGEE_BIN` で指定してください。
- 開発ビルドをソースから作るには Rust、Swift、Xcode が必要です。

  ```bash
  cargo build --manifest-path rust/Cargo.toml --release
  ```

---

## 上級：直結モード（実験的）

Skydive に任せる方法とは別に、bungee には独立した直結の経路もあります。入力なしの接続確認（`run`、`observe`、`doctor`、`auth`、`probe`）と、あなたがはっきり指示したときのマウス・キーボード操作です。公式アプリを通さない上級者向けの実験的な機能なので、使う前に [DISCLAIMER.md](DISCLAIMER.md) を必ず読んでください。

- 既定は観察のみで、OS への入力は一切行いません。`--live-input` を付けたときだけ、実際にクリックや入力をします。
- 画面収録の許可が必要で、実際のクリックや入力にはアクセシビリティの許可も必要です。許可したことは操作への同意になりません。
- ローカルの Codex OAuth セッションを使い、Codex と利用枠を共有します。`--timeout` は必ず短く設定してください。
- 操作中にマウスやキーボードに触れる、または Esc を 2 回押すと、直ちに中断します。中断後は自動で再試行しません。

普段は、先に紹介した Skydive への委託をおすすめします。

---

## ライセンス

MIT。[LICENSE](LICENSE) と [DISCLAIMER.md](DISCLAIMER.md) を参照してください。bungee は独立した非公式ツールで、Skydive の提供元とは関係ありません。

---

<div align="center">

**ひとこと伝えるだけ。あとは bungee にお任せ。**

</div>
