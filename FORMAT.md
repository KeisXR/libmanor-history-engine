# 履歴ストアの保存形式 v1

[BUILD.txt](BUILD.txt) に記載した版で、確定済みの時点からファイルを読み出すための仕様です。未完了の保存の復旧や書き込みには [Store](src/lib.rs) の API を使ってください。

## ストアとカタログ

`store.json` は UTF-8 の JSON です。`format` が 1 であることを確認します。`store_id` と `project_id` はそれぞれストアとプロジェクトを識別します。`large_threshold` は外部保存に切り替えるバイト数です。`cas_storage` は保存方式、`include_top_level` は対象範囲を表します。既存ファイルの読み出し方法はファイルごとのメタデータから判断します。

`repo.git/` はベア Git リポジトリです。`refs/libmanor/catalog` のコミットが現在のカタログを指します。ストアのコピーを作業ディレクトリにして、次のコマンドで確認できます。

```powershell
git --git-dir=repo.git show refs/libmanor/catalog:FORMAT
git --git-dir=repo.git show refs/libmanor/catalog:STATE
```

`FORMAT` は版番号の文字列です。`STATE` は `format`、`generation`、`live`、`dead` を持つ JSON です。未対応の版では読み出しを中止します。通常の復元対象は `live` のキーにある時点 ID です。`dead` は削除済みの時点を記録します。`index/` の SQLite インデックスはカタログから再構築できます。

`live/<point_id>/manifest` には、対応する `STATE.live[point_id]` と同じ情報が記録されます。`files_tree` と `meta_tree` は同じ時点の `files` と `meta` の Git ツリー ID です。`content_id` は、この順に 2 つのツリー ID を半角コロンでつないだ文字列を UTF-8 で表し、SHA-256 を小文字の 16 進数にした値です。時点 ID が異なっても同じ内容を指すことがあります。

## ファイルと外部保存データ

`meta` ツリーの各 blob は相対パスに対応する JSON です。`size` は元のバイト数、`sha256` は元の内容の SHA-256 です。`kind` に応じて読み出します。

| kind | 復元に使うデータ |
| --- | --- |
| `dir` | 空ディレクトリ。サイズは 0、ハッシュは空バイト列の値。 |
| `blob` | `files` ツリーの同じパスにある Git blob の内容。 |
| `cas` | `cas/sha256/aa/bb/<hash>` のファイル全体。 |
| `cas_chunks` | `chunks` 配列の順に `cas/chunks/sha256/aa/bb/<hash>` を復号して連結した内容。 |

`<hash>` は `cas` ではファイル全体、`cas_chunks` では各チャンクの元データの SHA-256 です。小文字の 16 進数 64 桁であることを先に確認します。`aa` はその先頭 2 桁、`bb` は次の 2 桁です。外部保存のとき、`files` 側には [Git LFS 形式のポインター](src/ids.rs) が入ります。ポインターのハッシュとサイズはファイル全体を表します。

## チャンクのフレーム

各チャンクには 16 バイトのヘッダーがあります。オフセットは 0 始まりです。

| オフセット | 内容 |
| --- | --- |
| 0–3 | ASCII で `LMCH` |
| 4 | 版番号 1 |
| 5 | 0 は無圧縮、1 は LZ4 ブロック |
| 6–7 | 予約領域。両方とも 0 |
| 8–15 | 展開後のバイト数。リトルエンディアンの符号なし 64 ビット整数 |
| 16 以降 | 格納データ |

`chunks` の各要素には `size` と `sha256` があります。ヘッダーの長さの値を `size` と照合し、この版のデコーダー上限である 8 MiB を超えたら中止します。各チャンクの展開後と、連結したファイル全体の両方でバイト数とハッシュを確認します。

## 読み出し時の注意

パスの検証、リンクや名前の衝突の検出、ツリーと外部保存データの照合はエンジンに任せることを推奨します。未知の形式や不一致を検出した場合は書き出しを中止し、元のストアを保全してください。カタログの参照や外部保存ファイルを手動で削除すると、ほかの時点からもデータを読み出せなくなることがあります。

実装は [catalog.rs](src/catalog.rs)、[cas.rs](src/cas.rs)、[chunk.rs](src/chunk.rs)、[walk.rs](src/walk.rs) を参照してください。
