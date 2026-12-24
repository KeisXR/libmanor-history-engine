# LibManor History Engine

LibManor の改変履歴を保存・検証・復元する Rust ライブラリです。Unity を起動せずに、保存した時点のファイルを別のフォルダーに書き出せます。

このリポジトリには、Windows 版 LibManor が参照するエンジンのソース、テスト、[保存形式の仕様](FORMAT.md)を収録しています。デスクトップ画面、Unity 拡張、Git 実行ファイルは別の配布物です。

## 対応するソース

- クレート名は `libmanor-history`、バージョンは `0.1.0` です。
- 元のリビジョンは `ec7f2ee72661d3824f7c7b9cfcc63d81653816a9` です。
- 公開用の履歴は独立しているため、ここでのコミット ID は元のリビジョンと異なります。対応するソースは [BUILD.txt](BUILD.txt) の先頭行で識別できます。

## ビルドと動作確認

Windows x64 で Rust stable（MSVC）、Visual Studio の C++ ビルドツールと Windows SDK、Git を用意します。Git は PATH に追加するか、環境変数 `LIBMANOR_GIT` に実行ファイルの絶対パスを設定してください。

```powershell
cargo build --locked --lib
cargo test --locked --lib --test roundtrip --test bplus_chunked
```

[roundtrip](tests/roundtrip.rs) は一時フォルダーで 2 時点を記録し、ストアを開き直して、各時点の書き出し結果を元のファイルとバイト単位で照合します。[bplus_chunked](tests/bplus_chunked.rs) は分割保存、破損の検出、転送の再開などを確認します。専用の空ボリュームを使用する容量不足試験などは既定で除外されます。

## 保存済みの履歴を読み出す

1. LibManor を終了し、履歴ストアのフォルダー全体を別の場所にコピーします。大きなファイルの復元には `cas/` のデータも必要です。
2. 自分で作成した信頼できるストアのコピーを `Store::open` で開き、`Store::list` で時点と利用可否を確認します。
3. 目的の `point_id` を選び、`Store::verify` が `Ok(true)` を返すことを確認します。
4. ストアや元のプロジェクトから離れた、まだ存在しないフォルダーを指定して `Store::plan_export` を呼び、返された計画を `Store::export` に渡します。

実装例は [tests/roundtrip.rs](tests/roundtrip.rs) にあります。書き出せるのは記録時の対象ファイルです。Unity エディターや外部パッケージなど、ストアに含まれないものは別途用意してください。履歴ストアには私的なファイルやパスが含まれるため、障害報告に添付しないでください。

## ライセンス

このリポジトリのソース、テスト、文書は [Mozilla Public License 2.0](LICENSE) で公開しています。依存ライブラリと Git にはそれぞれのライセンスが適用されます。

This Source Code Form is subject to the terms of the Mozilla Public
License, v. 2.0. If a copy of the MPL was not distributed with this
file, You can obtain one at https://mozilla.org/MPL/2.0/.
