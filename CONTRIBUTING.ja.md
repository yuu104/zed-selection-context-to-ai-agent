# 開発の手引き

English: [CONTRIBUTING.md](CONTRIBUTING.md)

どちらのエージェントの IDE 連携プロトコルも非公開なので、以下はほぼ実測で割った内容。
**CLI 側の更新で壊れたときに、何が壊れたのか分かる**ように書き残している。

## ビルドとテスト

```bash
cd server
cargo test          # 単体 + 通し
cargo build --release
cargo install --path .
```

通しのテストは実際のバイナリを起動し、CLI の役を演じる。
`127.0.0.1` の listen と Unix ソケットの束縛が必要なので、
それを禁じるサンドボックス下では失敗する。通常のシェルで実行する。

テストは `CLAUDE_CONFIG_DIR` と `CODEX_HOME` を
`/tmp/zsb-<pid>-<label>` に隔離するので、**自分の環境のエージェントには触らない。**
パスを短くしているのは意図的で、Unix ソケットのパスは約 100 バイトに収まる必要があり、
macOS の `$TMPDIR` はそれを超える。

WASM 拡張は Zed 自身がコンパイルする。単体で確認するには次を実行する。

```bash
cd extension
cargo build --target wasm32-wasip1
```

## なぜ言語サーバなのか

Zed の拡張 API には「選択範囲を読む」も「コマンドを登録する」も無い。
提供できるのは language / debugger / theme / icon theme / snippet / MCP server の
6 種だけ。

そこで **言語サーバとして登録する。**
Zed は選択が動くたび `textDocument/codeAction` を range 付きで投げてくるので、
そこから選択範囲を受け取る。送信ボタンも同じ仕組みで、コードアクションとして出し、
選ばれたら `workspace/executeCommand` で戻ってくる。

起動は `initialize` が届いてから行う。担当するワークスペースと、
Codex のソケットを取るかどうかは、どちらもその要求から読む。
コマンドライン引数はフォールバックにすぎない。
**settings.json に `binary.path` を書くと、Zed は拡張の引数を捨てる**からで、
しかもそれは多くの人が行き着く設定でもある。
重要な設定は `initializationOptions` に載せる必要がある。

```
┌──────────────┐   LSP (stdio)    ┌──────────────────────┐
│     Zed      │ ───────────────> │ zed-selection-bridge │
└──────────────┘                  └──┬────────────────┬──┘
                        WebSocket ───┘                └─── Unix ソケット
                  ~/.claude/ide/<port>.lock      ~/.codex/ipc/ipc.sock
                              │                         │
                    ┌─────────▼────────┐      ┌─────────▼────────┐
                    │ ターミナルの      │      │ ターミナルの      │
                    │ claude           │      │ codex            │
                    └──────────────────┘      └──────────────────┘
```

## 構成

| ファイル | 役割 |
|---|---|
| `extension/` | Zed 拡張（WASM）。バイナリを起動するだけ |
| `server/src/lsp.rs` | Zed 側。選択範囲の受け取りとコードアクション |
| `server/src/editor.rs` | 両エージェントが読むエディタ状態 |
| `server/src/text.rs` | 位置とパスの計算（UTF-16 オフセット、URI） |
| `server/src/guard.rs` | panic しても狂わない計数 |
| `server/src/bridge.rs` | Claude Code 用。ロックファイル、待ち受け、クライアント管理 |
| `server/src/mcp.rs` | Claude Code 用。MCP のやりとり。`IdeState` トレイト越しなのでソケット無しでテストできる |
| `server/src/ws.rs` | WebSocket の実装（RFC 6455） |
| `server/src/hash.rs` | SHA-1 / Base64 / UUID v4 |
| `server/src/codex/table.rs` | Codex の振り分け判断すべて。ソケットに触らないので全部単体テスト済み |
| `server/src/codex/broker.rs` | その表を包む入出力層 |
| `server/src/codex/client.rs` | 登録と `ide-context` の提供 |
| `server/src/codex/protocol.rs` | 封筒と `ide-context` ペイロード |
| `server/src/codex/frame.rs` | 枠組み（u32 LE 長 + JSON） |
| `tools/probe_codex_ipc.py` | `codex-tui` の役を演じ、ソケットの持ち主を調べる |

外部依存は `serde` と `serde_json` だけ。
WebSocket・SHA-1・Base64・UUID は自前で書いてそれを維持している。
いずれも仕様の既知の値に対するテストを持つ。

## Claude Code のプロトコル

| 項目 | 内容 |
|---|---|
| 鍵ファイル | `~/.claude/ide/<port>.lock`（ディレクトリ 0700 / ファイル 0600） |
| 中身 | `pid` / `workspaceFolders` / `ideName` / `transport` / `authToken` |
| 認証ヘッダ | `x-claude-code-ide-authorization` |
| サブプロトコル | `Sec-WebSocket-Protocol: mcp` を**返さないと即切断される** |
| ハンドシェイク | `initialize` → `notifications/initialized` → `ide_connected` → `tools/list` → `prompts/list` |
| ツール一覧 | 空で返すと接続を切られる |
| 待ち受け | IPv4 と IPv6 の両ループバック（`localhost` が `::1` に解決される場合がある） |
| 選択範囲の反映 | `selection_changed` 通知 |
| 明示送信 | `at_mentioned` 通知。`{filePath, lineStart, lineEnd}`、0 起点 |

### 名乗るツール

Zed はこちらを*クライアント*として扱うので、Zed しか知らない情報には手が届かない。
CLI が期待するツールは全部名乗る（空にすると切られる）が、
**答えられないものは MCP のエラーを返す。**
「診断は無い」「未保存では無い」と答えるのは、CLI がそれを信じて動く嘘になる。

| ツール | 挙動 |
|---|---|
| `getCurrentSelection` | 今のカーソル位置。空の範囲でもそのまま返す |
| `getLatestSelection` | 最後に実際に選択された範囲。カーソルが動いても残る |
| `getWorkspaceFolders` | Zed から渡されたワークツリー |
| `getOpenEditors` | Zed が開いている文書 |
| `getDiagnostics` / `checkDocumentDirty` | `isError`。言語サーバからは取得できない |
| `openFile` / `openDiff` / `closeAllDiffTabs` / `saveDocument` | `isError`。未対応 |

## Codex のプロトコル

Codex は向きが逆なので、同じ手は使えない。

| | Claude Code | Codex |
|---|---|---|
| 経路 | TCP WebSocket、ポートはロックファイル | 固定パスの Unix ソケット |
| 枠組み | JSON-RPC / MCP | リトルエンディアン u32 長 + JSON |
| 向き | IDE が **push** | CLI が **pull**（メッセージごと） |
| 認証 | トークン必須 | なし。ファイル権限のみ |
| 共存 | ポートごとにロックファイル | **ソケット 1 本、持ち主 1 人** |

ソケットは `$CODEX_HOME/ipc/ipc.sock`（`~/.codex/ipc/ipc.sock`）にあり、
**ルーター**として動く。クライアントが登録し、要求が来るとルーターが
各クライアントに「これを処理できるか」と尋ね、最初に「はい」と答えた相手に転送する。

ただしこのパスは常に使えるわけではない。Unix ソケットのパスは `sun_path`
（macOS では NUL 込み 104 バイト）に収まる必要があり、Orca が
`~/Library/Application Support` の下にアカウントごとに配る `CODEX_HOME` は
これを軽く超える。その場合 Codex は
`{一時ディレクトリ}/codex-ipc/ipc-{uid}.sock` にフォールバックするので、
こちらも同じ 2 つを同じ順で試す。最初の 1 つしか束縛しないと、
Codex は誰も居ないアドレスに話しかけることになる。

Codex CLI はクライアント専用で、振り分ける機能を持たない。
つまりソケットの持ち主が居なければ `/ide` は相手が居ないまま失敗する。
そこで両方やる。

```
ソケットは空いているか
 ├ はい → 束縛してルーターになる
 └ いいえ → 既存のルーターにクライアントとして参加する
```

どちらの場合も提供側は普通のクライアントとして繋ぐので、
`ide-context` に答えるコードは 1 本道になる。

| 段階 | メッセージ |
|---|---|
| 登録 | `{"type":"request","method":"initialize","params":{"clientType":"zed"}}` → `result.clientId` |
| 振り分け | ルーターが `client-discovery-request` を送る。自分のワークスペースなら `{"canHandle":true}` |
| 提供 | 元の要求が転送される。`result.ideContext` で返す |

### Codex に渡すもの

```json
{
  "activeFile": {
    "label": "main.rs",
    "path": "src/main.rs",
    "fsPath": "/repo/src/main.rs",
    "selection": { "start": {"line": 1, "character": 4}, "end": {"line": 1, "character": 19} },
    "activeSelectionContent": "println!(\"hi\");",
    "selections": [ "..." ]
  },
  "openTabs": [ { "label": "main.rs", "path": "src/main.rs", "fsPath": "..." } ]
}
```

`activeFile` は**今のカーソル位置**から作る。最後の実選択ではない。
Codex はこれを送るメッセージごとに同乗させるので、
ユーザーが既に離れた選択範囲を渡すと、**黙って間違ったコードにエージェントを向けてしまう。**

### 他のエディタの中継

ソケットを持つ者が全員分を振り分ける。つまりこちらが取れば、
他のエディタの Codex 通信もこちらを通る。そのため `table.rs` は以下を守る。

- 手当たり次第に配らず `targetClientId` を尊重する
- 待ち時間は呼び出し側の `timeoutMs` で上限を切る
- 転送は**自前の id** で行う。2 つのクライアントが両方 `"1"` を使っても
  互いの応答を受け取らない
- ブロードキャストには実際の送信者を刻む。`sourceClientId` を偽装できない
- 再登録には同じ client id を返す。相手が覚えていた `targetClientId` が生き続ける
- 提供者が死んだ要求には `client-disconnected` を返す。呼び出し側を待たせない
- 接続と切断を `client-status-changed` で知らせる

`table.rs` はソケットを持たないので、これらは全部単体テストできる。

## 上限

無制限な箇所は全部マシンを落とす手段になる。実際に一度落ちた。
新しい入出力経路には必ず上限を付ける。

| 対象 | 上限 |
|---|---|
| `selection_changed` のテキスト | 64 KB |
| WebSocket の 1 メッセージ | 8 MB |
| ハンドシェイクのヘッダ行長 / 行数 | 8 KB / 64 |
| 1 クライアントへの書き込み | 2 秒。超えたら切り離す |
| Claude のハンドシェイク | 10 秒 |
| 同時に処理する接続数 | 16（Claude）/ 32（Codex ルーター） |
| Codex の 1 フレーム | 16 MB（プロトコル上は 256 MB まで） |
| Codex の登録待ち | 10 秒。超えたら接続を切る |
| Codex の振り分け / 要求 | 2 秒 / 30 秒。呼び出し側の `timeoutMs` で更に短くなる |
| Codex の再接続 | 1 秒から 60 秒へ指数的に。直らないエラーは再試行しない |

## つまずいた点

どれも 1 回ずつデバッグの時間を溶かした。
今それらを守っているテストは、この表のために存在する。

| 症状 | 原因 |
|---|---|
| コードアクションが出ない | Zed の `$PATH` に cargo の bin ディレクトリが入っていない |
| `Failed to connect to Zed.` でログに何も出ない | IPv4 だけで待っていた。`localhost` が `::1` に解決される |
| 繋がった直後に切られる（`received method=` が出ない） | `Sec-WebSocket-Protocol: mcp` を返していなかった |
| 繋がるが動かない | `tools/list` を空で返していた |
| メモリを食い尽くして OS が止まる | `fs::read("/dev/urandom")` は終端が来ない |
| 1 行だけ選んだのに `@file#L15-16` になる | Zed は行全体の選択を「次の行の 0 文字目」で終える |
| Codex が `no-client-found` を返す | ソケットの持ち主に、そのワークスペースを担当するクライアントが居ない |
| Unix ソケットが `InvalidInput` で束縛できない | パスが `sockaddr_un` の約 100 バイト上限を超えている |
| settings.json の `--no-codex` が効かない | `binary.path` を書くと Zed が拡張の引数を捨てる。設定を `initializationOptions` に移した |

## 書き方の指針

- コメントは**なぜ**を書く。特にプロトコルにそう強制された箇所。
  プロトコルは非公開で、コードが唯一の記録になる。
- テスト名は「守っている振る舞い」を書く。対象の関数名ではない。
- assert のメッセージには実際の値を載せる。
  素の `assertion failed` からプロトコルを追うのは苦行。
- 依存を増やすより自前の 60 行を選ぶ。
  ただし仕様の既知の値に対するテストを付けることが条件。
