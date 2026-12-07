# 変更点

最新の変更(`search: スコアの数を config.toml から設定できるようにする`)の内容です。このファイルはコミットごとに書き直します。

## やったこと

検索のスコアに掛かる数を `[search.score]` で設定できるようにしました。

```toml
[search.score]
starts = 2.0        # タイトルの語の頭になっている区切り
joined = 4.0        # 並んだ区切りが 1 語になるもの(以前の `START_BOOST * 2.0`)
author = 8.0        # `[...]` の作者が長い区切りを全部持つ
own_spelling = 1.5  # 打った綴り(同じ語の他の綴りに対して)
translation = 0.5   # 訳(クエリの他のタイトル)の作品
most_joined = 4     # 1 語に繋ぐ区切りの数の上限(1 未満は 1)
```

- `src/textindex.rs` の 4 つの定数(`START_BOOST`、`AUTHOR_BOOST`、`OWN_SPELLING_BOOST`、`MOST_JOINED`)と `src/engine.rs` の `OTHER_TITLE_WEIGHT` を、`Score`(`TextIndex` が `RwLock` で持ち、`set_score` で入れ替える)と `[search.score] translation` にしました。
- `most_joined` は掛け算だけでなくクエリの形も変えます(`query_of` の繋ぎ方と、`store.rs` の `with_tag_boosts` がタグを引く窓)。0 は 1 として読むので、繋がない。
- `START_MIN`/`START_MAX` は `starts` フィールドの作りそのものなので定数のままです(変えるには索引の作り直しが要る)。

理由: どれが効いているかを実データで試すのに、そのたびにビルドし直す必要がありました。`[search] tag_boost` と同じく、`config.toml` で変えられるようにします。

## 確認したこと

節がないときの値は今までと同じなので、動きは変わりません。`cargo build --release` は通り、`cargo test --release` は 350 件(うち新規 2 件)が通ります。
