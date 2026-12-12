# 変更点

最新の変更(`works の (website, path) の索引`)の内容です。このファイルはコミットごとに書き換えます。

## やったこと

- `works` に `CREATE INDEX IF NOT EXISTS works_website_path ON works (website, path) WHERE deleted = 0` を足しました(`SearchStore::create_tables`、`src/store.rs`)。検証(`verify.rs`)は 20 バッチごとに `counts_of`(`SELECT COUNT(*) … WHERE website = ? AND deleted = 0`、`src/store.rs`)で作品数を数え直し、サイトごとのタスクが**同時に**それを呼びます。索引が無いとこの数え上げはテーブル全体の走査になり、本番の DB(1,060,739 件)で **82 秒**かかりました。読み取りの接続は 4 本(`READERS`、`src/store.rs`)しかないので、数本の走査で全部ふさがり、検索は空き接続を 10 秒以上待ちました(`sqlx::pool::acquire … aquired_after_secs=9.725160533`)。
- 索引は `due_checks`(`ORDER BY path`)の並びもそのまま使えるので、検証の 1 バッチの読み取りも速くなります。
- テスト `the_count_of_the_works_of_a_site_does_not_read_the_whole_table`(`src/store.rs`)を足しました。`EXPLAIN QUERY PLAN` が `works_website_path` を使うことを確かめます。

## 変わらないこと

- 検索の意味(`live=off`、並び、上限、`has_more`)は変えません。索引を 1 本足しただけで、SQL もコードの流れもそのままです。
- `works` への書き込みは索引の分だけ少し遅くなります(索引の大きさは約 1 件あたり数十バイト)。読み取りの接続数、`busy_timeout`、WAL の設定は変えません。
- 背景の仕事(クロール、検証、翻訳の補充、先読み)の間隔と同時数は変えません。
