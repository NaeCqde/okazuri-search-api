# 変更点

最新の変更(`api: /health を JSON で返し、準備完了まで 200 を返さない`)の内容です。このファイルはコミットごとに書き換えます。

## やったこと

- `GET /health` および `GET /api/v1/health` の応答を `text/plain` の `ok` から JSON(`application/json; charset=utf-8`)に変更しました。
  - 準備完了時: ステータス `200` と `{"code": 200, "message": "ok", "timestamp": <UNIX秒>}`
  - `[magazine]` が有効でカタログのコピー(`mirror_path`)がまだ作られていない間: ステータス `503` と `{"code": 503, "message": "not ready", "timestamp": <UNIX秒>}`
- 起動時の `Crawler` / `Verifier` の初期化とワーカー設定の検証を `TcpListener::bind` の前に移動し、すべての同期的な初期化(辞書・DB・検索インデックス・タグ・クローラ/検証設定)が終わるまでポートを待ち受けないようにしました。

## 変わらないこと

- `GET /health` と `GET /api/v1/health` の `Cache-Control` は引き続き `no-store` です。
- 他のエンドポイントの挙動は変わりません。

## テスト

`cargo test`: 354 件 + golden 3 件通過。
