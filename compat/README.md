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

## 結果 (2026-12-05、PostgreSQL 16.15 と比較)

520 文のうち、既存機能の 492 文 (未実装機能の分類を除く) では次の結果でした。

* 完全一致: 384 文 (78.0%)
* 位置情報を除けば一致: 432 文 (87.8%)
* 不一致: 60 文

NULL と三値論理の分類は 100% 一致しました。SELECT の基本、結合、トランザクションも 95% 前後一致しています。

### 既存機能で見つかった非互換

**値の違い (結果が変わるもの)**

1. numeric を内部で f64 にしているため、精度が足りません。`0.1 + 0.2 = 0.3` が `f` になります。`1 / 3.0` の桁数、20 桁の整数、`1e100` の表示も違います (10 文)。
2. float8 から integer への変換で、2.5 が 2 ではなく 3 になります (PostgreSQL は偶数への丸め)。
3. `char(n)` の末尾の空白が、連結で落ちません (`'abc'::char(5) || '|'` が `abc  |` になります)。
4. `true::text` が `true` ではなく `t` になります。
5. `(-0.0)::float8` が `0` ではなく `-0` になります。
6. `select null union select 1` や、`null` を含む `UNION` がエラーになります。型が決まっていないリテラルの扱いが PostgreSQL と違うためです。
7. `DEFAULT 'x' || 'y'` が構文エラーになります。`current_schema()` (括弧付き) も構文エラーになります。
8. `select * from (select 1)` (別名なしの FROM サブクエリ、PostgreSQL 16 から可) がエラーになります。
9. `UNION` の `ORDER BY` に式を書くと、PostgreSQL はエラーにしますが pgrs は通ってしまいます。
10. 型エラーで失敗した INSERT でも serial の値を 1 つ消費します。PostgreSQL は解析の段階でエラーにするので消費しません。
11. `gen_random_uuid()` が uuid 型ではなく text 型を返します。

**列名の違い**

12. `'42'::int` の列名が `int4` ではなく `?column?` になります。同じことが `::bool`、`cast(... as bigint)`、`'NaN'::float8` などで起きます。
13. `substring(...)` と `position(...)` の列名が `substr` と `strpos` になります。`::varchar(n)` と `::char(n)` の列名は `varchar` と `bpchar` になるべきところです。
14. `x > all (...)` と `x = any (...)` の列名が `__all__>` のような内部名になります。

**エラーメッセージの違い**

15. エラーの位置情報 (`LINE n:` とキャレット) を返していません。48 文はこの違いだけです。
16. 文の終わりで構文エラーになったとき、PostgreSQL は `syntax error at or near ";"` を返しますが、pgrs は `syntax error at end of input` を返します。
17. NOT NULL 違反で `DETAIL:  Failing row contains (...)` が付きません。
18. ヒントがありません (例: `Perhaps you meant to reference the column ...`)。メッセージが違うものもあります。
    * `aggregate functions are not allowed in WHERE`
    * `invalid reference to FROM-clause entry`
    * `value "3000000000" is out of range for type integer`
    * `function sum(unknown) is not unique`

**その他**

19. `START TRANSACTION` のコマンドタグが `BEGIN` になります。`SHOW DateStyle` の列名が小文字になります。
20. 既存の分類の中にある未対応の構文: 集約の `FILTER`、`WITH RECURSIVE`。

### 未実装機能 (参考)

日付と時刻の型、ウィンドウ関数、配列、json、bytea、正規表現、`generate_series`、`pg_catalog`、`information_schema`、`SAVEPOINT`、`LATERAL`、`UPDATE ... FROM`、行コンストラクタは未対応です。28 文中 1 文だけ一致しました。
