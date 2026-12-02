# 変更点

最新の変更(`translate: classic in the answer of /google/translate`)の内容です。このファイルはコミットごとに書き直します。

## やったこと

`GET /google/translate` の答えに `classic` を追加しました。クラシックモデルが作った翻訳(トークンが認められず、3 回尋ねてもクラシック)なら `true`、そうでなければ `false` です。保存済みの翻訳は `false` です。
