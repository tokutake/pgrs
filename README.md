# pgrs — PostgreSQL の Rust 移植

PostgreSQL のバックエンドを Rust で段階的に作り直すプロジェクトです。
外部クレートに依存せず、標準ライブラリだけで書いています。
`psql` などの既存クライアントから、PostgreSQL のワイヤプロトコル (v3) でそのまま接続できます。

```sh
cargo build --release
./target/release/pgrs -D ./data -p 5432      # データディレクトリを使って起動
psql -h 127.0.0.1 -p 5432 -U postgres         # 認証は trust 相当
```

`--memory` を付けると、永続化しないインメモリモードで起動します。

## 構成 (PostgreSQL のソースとの対応)

| モジュール | 役割 | PostgreSQL の対応箇所 |
|---|---|---|
| `lexer.rs` | 字句解析 (ドル引用、E'' 文字列、ネストコメント) | `parser/scan.l` |
| `parser.rs`, `ast.rs` | 再帰下降パーサ (演算子の優先順位は gram.y に準拠) | `parser/gram.y`, `nodes/parsenodes.h` |
| `planner.rs`, `plan.rs` | 名前解決、型推論、述語のプッシュダウン、ハッシュ結合、インデックススキャンの選択 | `parser/analyze.c`, `optimizer/` |
| `executor.rs` | 式の評価、集約、ソート、結合、集合演算、組み込み関数 | `executor/`, `utils/adt/` |
| `engine.rs` | セッション、トランザクションブロック、DDL/DML の実行 | `tcop/postgres.c`, `commands/` |
| `storage/` | MVCC ヒープ、B-tree インデックス、WAL、チェックポイント、8KB スロット付きページ | `access/heap`, `access/transam`, `storage/page` |
| `protocol.rs` | 簡易クエリと拡張クエリ (Parse/Bind/Describe/Execute/Sync) のプロトコル | `libpq/`, `tcop/` |

### トランザクションと永続化

* **MVCC**: タプルごとに xmin/xmax/cmin/cmax を持ち、スナップショットで可視性を判定します (`HeapTupleSatisfiesMVCC` と同じ考え方)。分離レベルは READ COMMITTED です。
* **書き込み競合**: 他のトランザクションが更新中の行に当たったときは、そのトランザクションの終了を待ってから文を再実行します (EvalPlanQual の簡略版)。デッドロックは待ち関係のグラフで検出します。
* **WAL**: コミットごとに redo レコードを 1 件書き、fsync してから応答します。各レコードには CRC32 と LSN が付きます。fsync はロックの外で行い、同時にコミットするトランザクションは 1 回の fsync を共有します (グループコミット)。
* **並列スキャン**: 3 万 2768 スロット以上の表の走査・WHERE・射影・集約、ハッシュ結合の探索側、DISTINCT、ソート、UPDATE の対象行と新しい値の計算は、CPU 数のスレッドで分担します (`PGRS_PARALLEL_WORKERS` で変更可)。結果の順序とエラーは 1 スレッドのときと同じです。
* **ロック**: ストレージは読み書きロックで守ります。自動コミットの SELECT は共有ロックで並行に動き、それ以外の文は排他ロックで 1 つずつ動きます。
* **チェックポイント**: ヒープを 8KB ページ形式で新しい世代ディレクトリに書き出し、`pg_control` をアトミックに置き換えてから WAL を切り詰めます。
* **リカバリ**: 起動時に最後のチェックポイントを読み、それ以降の WAL を再生します。末尾の書きかけのレコードは捨てます。

## 対応している SQL

* `CREATE/DROP TABLE`、`CREATE TABLE AS`、`ALTER TABLE` (ADD/DROP/RENAME COLUMN、RENAME TO)、`TRUNCATE`
* `CREATE [UNIQUE] INDEX`、`DROP INDEX`、`PRIMARY KEY`、`UNIQUE`、`NOT NULL`、`DEFAULT`、`serial`/`bigserial`
* `INSERT ... VALUES / SELECT / DEFAULT VALUES`、`ON CONFLICT DO NOTHING`、`RETURNING`
* `UPDATE`/`DELETE` (`WHERE`、サブクエリ、`RETURNING`)
* `SELECT`: `WHERE`、`GROUP BY`、`HAVING`、`ORDER BY` (NULLS FIRST/LAST)、`LIMIT`/`OFFSET`/`FETCH`、`DISTINCT`/`DISTINCT ON`
* 結合: INNER/LEFT/RIGHT/FULL/CROSS、`USING`、`NATURAL`、カンマ結合
* サブクエリ: スカラー、`IN`、`EXISTS`、`ANY`/`ALL`、相関サブクエリ、FROM 句のサブクエリ、`WITH` (CTE)
* `UNION`/`INTERSECT`/`EXCEPT` [ALL]、`VALUES`
* 型: `boolean`、`smallint`、`integer`、`bigint`、`real`、`double precision`、`numeric(p,s)`、`text`、`varchar(n)`、`char(n)`
* 集約: `count`、`sum`、`avg`、`min`、`max`、`bool_and`、`bool_or`、`string_agg` (`DISTINCT` 付きも可)
* `BEGIN`/`COMMIT`/`ROLLBACK`、`SET`/`SHOW`、`EXPLAIN`
* エラーは PostgreSQL と同じ SQLSTATE コードとメッセージで返します (例: `23505 duplicate key value violates unique constraint "t_pkey"`)

## テスト

PostgreSQL 本体の regress テストは使わず、このプロジェクト用に独自のテストを書いています。

```sh
cargo test
```

* `tests/queries.rs`: SQL の動作 (演算、NULL の三値論理、結合、集約、サブクエリ、制約、トランザクション、並行セッションの MVCC)
* `tests/durability.rs`: WAL の再生、チェックポイント (tid の詰め直しを含む)、書きかけの WAL、ロールバックした DDL
* `tests/parallel_scan.rs`: 並列スキャン・部分集約・並列ハッシュ結合・DISTINCT・ソート・IN (サブクエリ) の結果が 1 スレッドのときと同じこと (行とグループの順序、numeric の桁数、min/max の同値、同順位の行の順序、エラー、MVCC の可視性)
* `tests/index_order.rs`: インデックスのある整数列の `ORDER BY ... LIMIT` と `min`/`max` (索引を順にたどる経路) が、索引のない同じ表と同じ行・順序を返すこと (NULL の位置、同じキーの行の順序、MVCC の可視性)
* `tests/int_groups.rs`, `tests/int_distinct.rs`: 整数キー 1 つの GROUP BY と DISTINCT の高速経路が、一般の経路と同じ行・順序・エラーを返すこと (1 スレッドと 4 スレッド)
* `tests/fast_paths.rs`: 高速化した実行経路 (インデックスの範囲検索と IN リスト、IN (サブクエリ) のハッシュ化、上位 N 件のソート、整数キーの基数ソート、numeric の i128 高速経路、整数式の評価、ハッシュのキー、結合の列の省略、UPDATE の一意性検査、読み取りの並行実行、グループコミット)
* 各モジュール内の単体テスト (字句解析、構文解析、ページ形式、可視性判定、CRC、MD5、numeric のバイナリ形式など)

## 今後の予定 (未対応の主な機能)

1. システムカタログ (`pg_catalog`、`information_schema`)。対応すると psql の `\d` が使えるようになります。
2. 任意精度の `numeric` (現在は内部で f64 を使っています)
3. 日付と時刻の型 (`date`、`timestamp`、`interval`)、`bytea`、`json`/`jsonb`、配列
4. ウィンドウ関数、`WITH RECURSIVE`、`LATERAL`、`UPDATE ... FROM`
5. `COPY`、パスワード認証 (SCRAM)、SSL
6. REPEATABLE READ / SERIALIZABLE、行ロック (`SELECT ... FOR UPDATE`)、SAVEPOINT
7. ストレージ: バッファマネージャとページ単位の差分書き込み、TOAST、コストベースのオプティマイザ
