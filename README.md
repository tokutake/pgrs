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
データの置き場所は切り替えられます。オブジェクトストレージに置くと、読み取り専用レプリカを何台でも足して読み取りをスケールアウトできます ([スケールアウトとサーバレス運用](#スケールアウトとサーバレス運用))。

## 構成 (PostgreSQL のソースとの対応)

| モジュール | 役割 | PostgreSQL の対応箇所 |
|---|---|---|
| `lexer.rs` | 字句解析 (ドル引用、E'' 文字列、ネストコメント) | `parser/scan.l` |
| `parser.rs`, `ast.rs` | 再帰下降パーサ (演算子の優先順位は gram.y に準拠) | `parser/gram.y`, `nodes/parsenodes.h` |
| `planner.rs`, `plan.rs` | 名前解決、型推論、述語のプッシュダウン、ハッシュ結合、インデックススキャンの選択 | `parser/analyze.c`, `optimizer/` |
| `executor.rs` | 式の評価、集約、ソート、結合、集合演算、組み込み関数 | `executor/`, `utils/adt/` |
| `engine.rs` | セッション、トランザクションブロック、DDL/DML の実行 | `tcop/postgres.c`, `commands/` |
| `storage/` | MVCC ヒープ、B-tree インデックス、WAL、チェックポイント、8KB スロット付きページ、レプリカの追従 | `access/heap`, `access/transam`, `storage/page`, `replication/` |
| `storage/blob.rs`, `storage/s3.rs` | データの置き場所 (ローカルディレクトリ / S3 互換オブジェクトストレージ) | — |
| `protocol.rs` | 簡易クエリと拡張クエリ (Parse/Bind/Describe/Execute/Sync) のプロトコル。結果の行は 1 つのバッファに直接書き出す | `libpq/`, `tcop/` |

### トランザクションと永続化

* **MVCC**: タプルごとに xmin/xmax/cmin/cmax を持ち、スナップショットで可視性を判定します (`HeapTupleSatisfiesMVCC` と同じ考え方)。分離レベルは READ COMMITTED です。
* **書き込み競合**: 他のトランザクションが更新中の行に当たったときは、そのトランザクションの終了を待ってから文を再実行します (EvalPlanQual の簡略版)。デッドロックは待ち関係のグラフで検出します。
* **WAL**: コミットごとに redo レコードを 1 件書き、永続化してから応答します。各レコードには CRC32 と LSN が付きます。ローカルディレクトリではファイル `pg_wal` に書いて fdatasync し (ファイルは 1 MiB ずつ先に 0 で埋めておき、コミットごとにファイルサイズを更新しない)、オブジェクトストレージではまとめて 1 つのオブジェクト `wal/<先頭LSN>` として PUT します。書き込みはロックの外で行い、同時にコミットするトランザクションは 1 回の fsync / PUT を共有します (グループコミット)。
* **並列スキャン**: 3 万 2768 スロット以上の表の走査・WHERE・射影・集約、ハッシュ結合の探索側、DISTINCT、ソート、UPDATE の対象行と新しい値の計算は、CPU 数のスレッドで分担します (`PGRS_PARALLEL_WORKERS` で変更可)。結果の順序とエラーは 1 スレッドのときと同じです。
* **ロック**: ストレージは読み書きロックで守ります。自動コミットの SELECT は共有ロックで並行に動き、それ以外の文は排他ロックで 1 つずつ動きます。
* **チェックポイント**: ヒープを 8KB ページ形式で新しい世代 (`base/<世代>-<ID>/`) に書き出し (大きな表は 6 万 5536 行ごとに全 CPU で並列に符号化し、8 MiB 以下のセグメント `<OID>`, `<OID>.1`, `<OID>.2`, ... に分けます)、それを指す制御レコード `control/<世代>` を作成してから WAL を切り詰めます。以前の形式 (`pg_control`) のデータディレクトリもそのまま読め、次のチェックポイントで新しい形式に移ります。
* **リカバリ**: 起動時に最後のチェックポイントを読み、それ以降の WAL を再生します。末尾の書きかけのレコードは捨てます。

## スケールアウトとサーバレス運用

コンピュート (pgrs のプロセス) が状態を持たないように、データをオブジェクトストレージ (S3、Cloudflare R2、MinIO など S3 互換のもの) に置けます。
書き込みを受けるプライマリは 1 台で、読み取り専用のレプリカは同じストレージを見て何台でも起動できます。
コンテナや VM が落ちたり入れ替わったりしても、新しいプロセスがストレージから状態を復元します。

```sh
cargo build --release --features s3      # HTTPS クライアント (ureq) を含めてビルド。既定のビルドは依存なしのまま

export AWS_ACCESS_KEY_ID=... AWS_SECRET_ACCESS_KEY=... AWS_REGION=ap-northeast-1
# R2 / MinIO などは AWS_ENDPOINT_URL=https://<account>.r2.cloudflarestorage.com (R2 は AWS_REGION=auto)

pgrs --store s3://my-bucket/prod -h 0.0.0.0 -p 5432                      # プライマリ (1 台)
pgrs --store s3://my-bucket/prod -h 0.0.0.0 -p 5432 --replica            # レプリカ (必要なだけ)
```

| 設定 | 環境変数 | 既定値 |
|---|---|---|
| `-D DIR` / `--store LOCATION` / `--memory` | `PGRS_STORE` | `./data` |
| `--replica` | `PGRS_REPLICA=1` | プライマリ |
| `-p PORT` / `-h ADDR` | `PORT` / `PGRS_HOST` | `5432` / `127.0.0.1` |
| `--max-connections N` | `PGRS_MAX_CONNECTIONS` | `1000` |
| `--poll-interval MS` (レプリカが新しい WAL を確認する間隔) | `PGRS_POLL_INTERVAL_MS` | `1000` |

`--store` には `s3://BUCKET/PREFIX`、`file:///PATH` (またはパス)、`memory://` を指定できます。
ローカルディレクトリでも、同じディレクトリを指すレプリカを起動できます (`--store DIR --replica`)。

### 瞬時に 10 倍へスケールする

レプリカは状態を持たないので、負荷が急に 10 倍になったら同じ `--store` を指すレプリカを 10 倍の台数起動するだけです。
新しいレプリカがリクエストを受けられるまでの時間 (コールドスタート) は次のように短くしています。

* **セグメント分割**: チェックポイントは大きな表を 8 MiB 以下のオブジェクトに分けて書きます。新しいサーバは全セグメントを 32 並列で GET します。オブジェクトストレージは 1 本の長い GET より並列の短い GET のほうがずっと速いため、表が 1 つだけでも帯域を使い切れます。
* **並列の復号**: 取得したセグメントの 8KB ページの復号を全 CPU で分担します。
* **索引の一括構築**: 索引はキーを並べ替えてから木を下から組み立て (1 件ずつ挿入するより数倍速い)、索引ごとに別のスレッドで作ります。`CREATE INDEX` も同じ経路です。
* **読み込み中も止めない**: 既存のレプリカがプライマリの新しいチェックポイントを読み直す間は、古い状態のまま読み取りに答え続け、読み終えた時点で切り替えます。

プライマリが落ちたときに別のサーバが引き継ぐ時間も同じだけ短くなります。
`cargo run --release --example coldstart [行数] [表の数] [s3]` で測れます (`s3` を付けると、1 リクエストごとに 20 ms + 1 本あたり 100 MB/s の転送時間を模擬します)。4 CPU での結果:

| データ (各表に主キーと索引 1 つ) | 変更前 | 変更後 |
|---|---|---|
| 100 万行・1 表 (メモリ上のストア) | 263 ms | 196 ms |
| 100 万行・4 表 (メモリ上のストア) | 251 ms | 105 ms |
| 400 万行・4 表 (メモリ上のストア) | 1.25 s | 0.48 s |
| 100 万行・1 表 (S3 相当の遅延) | 831 ms | 301 ms |
| 100 万行・4 表 (S3 相当の遅延) | 461 ms | 238 ms |
| 400 万行・4 表 (S3 相当の遅延) | 1.73 s | 0.56 s |

起動中のレプリカはまだポートを開かないため、ロードバランサの TCP ヘルスチェックはそのまま「準備ができた」合図になります。

### 仕組み

* **レプリカ**: 起動時に最新のチェックポイントを読み、そのあとは `--poll-interval` ごとにプライマリが書いた WAL を取り込みます。1 つの WAL レコード (= 1 トランザクション) は丸ごと適用するので、途中までの状態は見えません。プライマリが新しいチェックポイントを書くと (行の tid を詰め直すため)、レプリカはそのチェックポイントから読み直します。
* **書き込みの拒否**: レプリカへの書き込みは、PostgreSQL のホットスタンバイと同じく `25006 cannot execute INSERT in a read-only transaction` を返します。`SHOW transaction_read_only`、`pg_is_in_recovery()`、接続時の `in_hot_standby` / `default_transaction_read_only` でロールを判別できます。
* **振り分け**: libpq の複数ホスト指定がそのまま使えます。書き込みは `host=a,b,c target_session_attrs=read-write` でプライマリへ、読み取りは `target_session_attrs=prefer-standby load_balance_hosts=random` (libpq 16 以降) でレプリカへ分散できます。前段に TCP ロードバランサを置いてもかまいません。
* **フェイルオーバー**: プライマリが落ちたら、どこかで `--replica` なしで起動し直せば新しいプライマリになります。WAL と制御レコードは「既存なら失敗する」条件付き書き込み (`If-None-Match: *`) で作るため、旧プライマリが生きていても履歴を上書きできません。新しいプライマリは起動時に次の LSN を確保するので、旧プライマリは次の書き込みに失敗し、その時点でレプリカに切り替わります。
* **接続数の上限**: 上限を超えた接続には `FATAL 53300 sorry, too many clients already` を返して切断します。アクセスが急増してもスレッドとメモリを使い切って全体が落ちることはなく、あふれた分だけがエラーになります。

### 制約

* 書き込みはプライマリ 1 台に集まります。スケールアウトするのは読み取りだけです。
* レプリケーションは非同期です。レプリカには最大でおよそ `--poll-interval` の遅れがあり、プライマリに書いた直後にレプリカから読んでも見えないことがあります。
* オブジェクトストレージでは、コミットの遅延に PUT 1 回分 (数十 ms) が加わります。同時に来たコミットは 1 回の PUT にまとめます。
* チェックポイントはデータベース全体を書き出し、その間は他の処理を止めます。WAL が 16MB またはオブジェクト 500 個を超えると実行され、そのたびに各レプリカもデータベース全体を読み直します。
* 起動時にデータベース全体をメモリに読み込みます。読み込みは並列化していますが、コールドスタートの時間とメモリ量はデータ量に比例します (目安は上の表)。
* フェンシングは、条件付き PUT に対応したストアが前提です (S3、R2、MinIO は対応)。ローカルディレクトリでは、プライマリは 1 プロセスだけにしてください。
* レプリカのポーリングごとに LIST が 2 回発生します。台数と間隔に応じてリクエスト料金がかかります。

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
* `tests/scaling.rs`: オブジェクトストレージ上での再起動、レプリカの追従 (チェックポイントをまたぐ場合を含む)、並行読み取りの一貫性、二重プライマリのフェンシング、接続数の上限、セグメントに分けたチェックポイントを並列に読み込んだ結果 (索引を含む) がプライマリと同じこと
* `tests/s3_store.rs`: S3 クライアント (`cargo test --features s3` で実行)。SigV4 署名を検証する S3 互換のテスト用サーバに対して、条件付き PUT、一覧のページング、リトライ、データベース全体の動作を確認
* 各モジュール内の単体テスト (字句解析、構文解析、ページ形式、可視性判定、CRC、MD5、numeric のバイナリ形式など)

## 今後の予定 (未対応の主な機能)

1. システムカタログ (`pg_catalog`、`information_schema`)。対応すると psql の `\d` が使えるようになります。
2. 任意精度の `numeric` (現在は内部で f64 を使っています)
3. 日付と時刻の型 (`date`、`timestamp`、`interval`)、`bytea`、`json`/`jsonb`、配列
4. ウィンドウ関数、`WITH RECURSIVE`、`LATERAL`、`UPDATE ... FROM`
5. `COPY`、パスワード認証 (SCRAM)、SSL
6. REPEATABLE READ / SERIALIZABLE、行ロック (`SELECT ... FOR UPDATE`)、SAVEPOINT
7. ストレージ: バッファマネージャとページ単位の差分書き込み、TOAST、コストベースのオプティマイザ
