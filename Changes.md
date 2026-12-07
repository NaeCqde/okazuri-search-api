# 変更点

最新の変更(`search: 作者の点を 16 に`)の内容です。このファイルはコミットごとに書き換えます。

## やったこと

`[search.score] author` の既定を 8.0 から **16.0** にしました。クエリがタイトルの `[...]` の作者名を全部含むとき、その作品に足す点数です(以前の 2 倍)。

- `src/config.rs` の `ScoreConfig::default` と `src/textindex.rs` の `Score::default` の両方。
- 設定ファイルに `[search.score] author` を書けば、そちらが優先です(今までどおり)。

## 変わらないこと

- 他の数(`starts` 2.0、`joined` 4.0、`own_spelling` 1.5、`translation` 0.5、`most_joined` 4)はそのまま。
- 作者タグの重み(`[search] tag_boost` の `author` 8.0)は別物なので、そのまま。

## テスト

`cargo test --release`: 353 件通過(既定を確かめる `config` のテストを 16.0 に合わせた)。
