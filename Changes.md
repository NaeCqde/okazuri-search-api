# 変更点

最新の変更(`translate: a text that the classic model answered even once is logged with the count`)の内容です。このファイルはコミットごとに書き直します。

## やったこと

クラシックモデルが 1 回でも答えたテキストは、警告の行にテキスト・言語の組み合わせ・回数を残します(`log.queries` が既定の `errors` でも入ります)。3 回ともクラシックだったときは、これまでどおりエラー(502)です。
