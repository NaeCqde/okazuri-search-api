# 変更点

最新の変更(`ci: latest を作るのは main とタグの push だけ`)の内容です。このファイルはコミットごとに書き直します。

## やったこと

`ci.yml` を走らせるのは main への push、バージョンタグ、pull request だけにしました(これまでは `branches: ["**"]` でどのブランチへの push でも走っていました)。`latest` を作るのは main とバージョンタグだけで、ブランチへの push は何も作らず、pull request は何も公開しません。

理由: ワークフローは push されたコミットのものが使われるので、古いブランチを push するとそのブランチの古い `ci.yml` が走り、その古いコミットから `latest` を作っていました。2026-12-05 12:15 に約 20 本の古いブランチがまとめて push され、11-19 のビルドが `latest` になり、gh-updater がそれを本番(okazuri.nae.quest)に配備しました。

## 確認したこと

`cargo test` は関係なし(ワークフローのみ)。`actionlint` で構文を確認。
