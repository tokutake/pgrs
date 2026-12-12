# PostgreSQL との互換性比較

本物の PostgreSQL と pgrs に同じ SQL を流し、psql の出力を文ごとに比べる仕組みです。
SQL はこのプロジェクト用に書いたもの (`cases/*.sql`) で、PostgreSQL 本体の regress テストは使っていません。

## 実行方法

```sh
cargo build --release
# 参照用の PostgreSQL を起動しておく (例: ポート 55433、ロケール C.UTF-8、trust 認証)
initdb -D /tmp/pgref -A trust --locale=C.UTF-8 -E UTF8
pg_ctl -D /tmp/pgref -o '-p 55433' start
python3 compat/compare.py --pg-port 55433
```

* ケースファイルごとに、PostgreSQL 側では新しいデータベースを作り、pgrs 側では `--memory` で新しいサーバーを起動します。
* 比べるのは、結果の表、コマンドタグ、NOTICE、ERROR/DETAIL/HINT を含む psql の出力全体です。
* 結果は `compat/REPORT.md` に書き出されます。分類ごとの一致率と、一致しなかった文の両方の出力が載ります。
* 「位置情報のみ差」は、PostgreSQL がエラーに付ける `LINE n:` とキャレット (`^`) の行を除けば一致するものです。
* pgrs は文字列をバイト順で比べるため、参照側のロケールは C にそろえています。

* `--cases-dir DIR` を付けると、別のディレクトリの `*.sql` を同じ方法で比べられます (使い捨ての確認用)。

## 結果 (2026-12-05、PostgreSQL 16.15 と比較)

既存機能の 492 文 (未実装機能の分類を除く) は、エラー位置の `LINE n:` とキャレットも含めて **492 文すべて完全一致** しました (修正前の初回測定は 384 文、78.0%)。

主に次の違いを直しました。

* エラーの位置情報: ErrorResponse に位置 (P フィールド) を付け、PostgreSQL と同じ字句 (列参照、演算子、関数、リテラル、INSERT の列や値など) を指すようにしました。
* numeric を f64 から任意精度の十進数に置き換えました。表示桁数 (dscale)、割り算の桁数 (select_div_scale)、`^`、`sqrt`、`ln`、`exp`、`log` の桁数は PostgreSQL の規則どおりです。
* 型の決まっていない文字列リテラルを、PostgreSQL と同じく解析時に変換します (`UNION`、`INSERT ... SELECT`、型の不正はリテラルの位置で報告)。
* 列名を FigureColname の規則どおりにしました (`::int` は `int4`、`CASE` は ELSE の名前など)。
* GROUP BY の結果を、PostgreSQL の HashAggregate と同じ順番で返します (PostgreSQL のハッシュ関数と simplehash の走査順を再現)。
* ヒントと詳細 (`Perhaps you meant to reference the column ...`、`Failing row contains (...)` など) を付けるようにしました。
* 集約の `FILTER`、`WITH RECURSIVE`、CTE の列名リスト、別名なしの FROM サブクエリ、uuid 型、`START TRANSACTION` のタグなどに対応しました。

### 未実装機能 (参考)

`90_unimplemented.sql` に挙げた機能 (日付と時刻の型、ウィンドウ関数、配列、json、bytea、正規表現、`generate_series`、`pg_catalog`、`information_schema`、`SAVEPOINT`、`LATERAL`、`UPDATE ... FROM`、行コンストラクタ) は、その後すべて実装しました。
この環境には PostgreSQL 本体がないため、これらの文の出力は PostgreSQL とは比較していません (上の表は実装前の測定結果のままです)。
代わりに、既存の 505 文 (`01`〜`15`) を実装前のバイナリと現在のバイナリで実行して出力を比べ、差がない (= 実装前に 100% 一致していた出力が変わっていない) ことを確認しています。
新機能の期待値は `tests/new_features.rs` に PostgreSQL 16 の挙動として書いてあります。
