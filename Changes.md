# 変更点

最新の変更(`translate: a classic answer after the last try is an error`)の内容です。このファイルはコミットごとに書き直します。

## やったこと

`GET /google/translate` は、3 回尋ねてもクラシックモデルが答えたとき、その答えを返さずエラー(502)にします(ブリッジを使わない設定を除く)。
