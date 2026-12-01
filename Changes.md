# 変更点

最新の変更(`translate: from/to for every language of Google Translate, save=off, order of the requests`)の内容です。このファイルはコミットごとに書き直します。

## やったこと

`GET /google/translate` に `from` と `to` を追加しました。Google 翻訳の言語すべて(`ja`、`en`、`zh-CN`、`ko` など)が使えます。指定がなければ `from=auto`、
`to=en`(`q` が英語なら `ja`)で、応答の `from` には Google が見つけた言語が入ります。日本語と英語の組み合わせだけが保存済みの翻訳を使い、ほかの組み合わせは
毎回 Google に尋ねて、何も保存しません。`/hitomila/translate` と `/auto/translate` の `from` と `to` は `ja` と `en` だけです。

`/google/translate` に `save=off` を追加しました(既定は `on`)。日本語と英語の組み合わせでも、Google 翻訳が作った翻訳を保存しません。`/auto/translate` には付けません。

Google 翻訳を尋ねる順番を 3 段にしました。検索の中の呼び出し、`/google/translate` と `/auto/translate` のリクエスト、先読みのバッチ処理(fill)の順です
(`gtranslate::Priority`)。前のものが尋ねられている間、後ろのものは最大 60 秒待ちます。

`tools/google-translate-bridge` は、`ja` と `en` だけでなく、Google 翻訳のどの言語コードも受け付けます。
