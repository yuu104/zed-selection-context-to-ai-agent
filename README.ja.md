# Selection Context to AI Agent

Zed で選択したコードを、**別のターミナルで動いているエージェント**に送る Zed 拡張。
Claude Code と Codex に対応する。

Ghostty や iTerm で `claude` / `codex` を動かしていても届く。
Zed 内蔵ターミナルである必要はなく、Zed のエージェントパネルも経由しない。

English: [README.md](README.md) · 開発者向け: [CONTRIBUTING.ja.md](CONTRIBUTING.ja.md)

```
Zed でコードを選択 → cmd+. → 「Send to Claude Code」
                                    ↓
                     Ghostty の claude に @ 参照が入る
```

## 必要なもの

- macOS または Linux
- Zed
- **Rust ツールチェイン。** 橋渡し役はネイティブバイナリで、自分でビルドする。
  ビルド済みの配布はまだ無い
- Claude Code CLI / Codex CLI のどちらか、または両方

## 導入

### 1. バイナリ

```bash
cd server
cargo install --path .
```

拡張は `settings.json` → `$PATH` → `$HOME/.cargo/bin` の順に探す。
GUI から起動した Zed は login shell の `$PATH` を全部引き継がないので、
`cargo install` だけでは見つからないことがある。

### 2. 拡張

Zed で `cmd+shift+p` → `zed: install dev extension` → この repo の
`extension/` を選ぶ。

そのあと Zed を再起動する。

## 使う

### Claude Code

ターミナルでプロジェクトのディレクトリに移動して `claude` を起動し、`/ide` を実行する。
Zed が開いているワークツリーと同じディレクトリであること。
CLI はそこを見てどのエディタに繋ぐかを決める。
`Connected to Zed.` と出れば成功。

そのあと Zed でコードを選択して `cmd+.` → **Send to Claude Code**。

届くと Zed に `Sent to Claude Code — main.rs:12-30` と出る。
未接続のときは警告が出るので、**送ったつもりで送れていない状態にはならない。**

Claude Code に届くものは 2 つあり、役割が違う。

| | きっかけ | 何が起きるか |
|---|---|---|
| 選択範囲の反映 | 自動。選択が動くたび | エージェントが参照できる背景の文脈になる |
| 明示送信 | `cmd+.` → 送る | プロンプト欄に `@file#L15-16` が入る |

自動の方は「今何を見ているか」に答えられるようにするもの。
明示送信は、そのコードを指示に組み込む操作。

### Codex

ターミナルでプロジェクトのディレクトリに移動して `codex` を起動し、`/ide` を実行する。
`Connected to your IDE.` と出れば成功。

以降、送るメッセージごとに選択範囲と開いているファイルが同乗する。
**Codex に明示送信は無い。** いつ聞くかは CLI が決めるので、メニュー項目も無い。

## 設定

### バイナリの場所を指定する

開発中に便利。

```json
{
  "lsp": {
    "selection-bridge": {
      "binary": {
        "path": "/path/to/repo/server/target/release/zed-selection-bridge"
      }
    }
  }
}
```

### Codex 対応を切る

Codex のソケットは持ち主が 1 人だけで、
**それを持つ者が他のエディタ分も含めて振り分ける。**
その役を引き受けさせたくない場合はこう書く。

```json
{
  "lsp": {
    "selection-bridge": {
      "settings": { "codex": { "enabled": false } }
    }
  }
}
```

Claude Code 側には影響しない。

## 動かないとき

Zed の `dev: open language server logs` → **Selection Bridge** に動作が出る。
よくある原因は以下。

| 症状 | 原因 |
|---|---|
| `cmd+.` に **Send to Claude Code** が出ない | Zed がバイナリを見つけられていない。上記の `binary.path` を書く |
| `claude` が `Failed to connect to Zed.` | 古いロックファイルが残っている、または橋渡しが起動していない。ログを見る |
| Codex が `no-client-found` を返す | ソケットの持ち主に、そのワークスペースを担当するクライアントが居ない。Zed が開いているのと同じディレクトリで `codex` を起動する |
| ログに `[codex] skipping ... bytes` が出る | `CODEX_HOME` が深すぎて Unix ソケットのパス長を超えている。代わりに `{一時ディレクトリ}/codex-ipc/` で待ち受ける。Codex 側も同じ `TMPDIR` で動いていれば見つけられる |
| Zed に Codex スレッドが開いてしまう | それは Zed 標準の `cmd+>`（`agent::AddSelectionToThread`）。`cmd+.` の隣にある。邪魔なら `keymap.json` で解除する |

## 注意

どちらのプロトコルも非公開。
[claudecode.nvim](https://github.com/coder/claudecode.nvim)、
オープンソースの Codex CLI、Codex の VS Code 拡張に入っているルーター実装を
読んで作った。**CLI 側の更新で壊れる可能性がある。**

Codex のソケットには認証が無い。同じユーザー権限で動くプロセスは誰でも
選択範囲を取れる。これは Codex の設計で、こちらが広げたものではない。

macOS と Linux 向け。どちらのエージェントも Unix 系を前提とした
パスと通信方式を使う。

## ライセンス

[MIT](LICENSE) © Yusei Toyoshima
