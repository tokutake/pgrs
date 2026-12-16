# pgrs — PostgreSQL の Rust 移植

PostgreSQL のバックエンドを Rust で段階的に作り直すプロジェクトです。
外部クレートに依存せず、標準ライブラリだけで書いています (S3 と TLS は、それぞれ `--features s3` / `--features tls` を付けたときだけ依存を使います)。
`psql` などの既存クライアントから、PostgreSQL のワイヤプロトコル (v3) でそのまま接続できます。

```sh
cargo build --release
./target/release/pgrs -D ./data -p 5432      # データディレクトリを使って起動
psql -h 127.0.0.1 -p 5432 -U postgres         # 認証は trust 相当 (--password を付けると SCRAM-SHA-256)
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
* **取得・復号・索引をパイプラインにする**: 以前は「全セグメントの GET が終わる → 全部を復号 → 表を組み立てる → 索引を作る」を順に待っていました。今はセグメントが届いた順に CPU のワーカーが復号し、同じジョブでそのセグメントの索引キーも並べ替えておきます。表の最後のセグメントを復号し終えた時点で、索引はセグメントごとの整列済みの列をマージするだけのジョブとして始まり、表の組み立て (セグメント単位の連続したスロットをまとめて移すだけ) と並行して進みます。ほかの表のダウンロードもその間続きます。準備ができるまでの時間は「全体の取得 + 最後の表の仕上げ」に近づき、取得済みのセグメントの生データは復号したそばから捨てるので、読み込み中のメモリの山も小さくなります。
* **制御レコードを LIST せずに見つける**: プライマリはチェックポイントの制御レコードを作るたびに、その写しを決まった名前 `control-latest` に PUT します。新しいレプリカはこれを GET 1 回で読んで、すぐにセグメントと WAL の取得を始めます (以前は `control/` の LIST と GET の 2 往復)。写しはあくまで手がかりで、古くてヒープや WAL がもう消えていれば読み込みが失敗し、その場で LIST から読み直します。壊れていれば無視します。動いているレプリカの読み直しは写しを使わないので、時間が巻き戻ることはありません。プライマリの起動も従来どおり LIST で最新を探します。
* **WAL を並行して取得する**: 制御レコードには再生を始める WAL の位置が書いてあるので、新しいサーバはヒープを読み込むのと同時に WAL の LIST と GET を始めます。以前はヒープを読み終えてから WAL を取得していたため、前回のチェックポイントのあとに書かれた WAL オブジェクト (チェックポイントの条件は 500 個なので、平均 250 個ほど) の往復時間がそのままコールドスタートに上乗せされていました。チェックポイントが覆わない WAL オブジェクトは次の次のチェックポイントまで消されないので、並行して読んでも欠けません。
* **読み込み中も止めない**: 既存のレプリカがプライマリの新しいチェックポイントを読み直す間は、古い状態のまま読み取りに答え続け、読み終えた時点で切り替えます。
* **チェックポイントで読み直さない**: チェックポイントは通常タプル ID (tid) を変えずに書き出すので、既存のレプリカはデータベースを読み直さず、WAL を当て続けるだけでチェックポイントをまたげます (取得するのは制御レコードと WAL の数 KB だけ)。以前は、チェックポイントのたびに全レプリカがデータベース全体を GET し直していたため、レプリカを 10 倍にするとストレージからの転送量も 10 倍になっていました。tid を詰め直すのは、削除や更新で空いたスロットが生きている行数 (と 6 万 5536) を超えたときだけで、そのときは制御レコードの「tid エポック」が変わり、レプリカは従来どおり読み直します。チェックポイントが覆う WAL オブジェクトは次のチェックポイントまで残すので、少し遅れていたレプリカも WAL で追いつけます。チェックポイントの位置に達したら、表の構成と行数が制御レコードと一致するかを確かめ、食い違えば読み直します。

* **ポーリングで LIST しない**: レプリカが新しい WAL を確認するのは、次の WAL オブジェクト (`wal/<適用済みの LSN + 1>`。名前が決まっている) への GET 1 回です。何もなければ自分のチェックポイントの制御レコードへの GET をもう 1 回行い、必要な WAL がまだ残っていることを確かめて終わります。新しい WAL があれば、それより後のキーだけを LIST 1 回 (`start-after`) で得て並列に GET します。以前はポーリングごとに LIST を 3 回行っていました。S3 の LIST は GET の 12.5 倍の料金で、応答は残している WAL オブジェクトの数 (最大 1000 個ほど) に比例して大きくなるため、レプリカを 10 倍にすると LIST の料金と転送量も 10 倍になっていました。今は待機中のレプリカ 1 台あたりのリクエスト料金がおよそ 19 分の 1 になり、レプリカを 10 倍にしても、ポーリングのリクエスト料金は以前の 1 台分 (LIST 3 回 = GET 37.5 回分) より少なく済みます (GET 20 回分)。tid の詰め直しを知るために制御レコードを LIST する必要もありません。プライマリはチェックポイントの直後 (と、新しいプライマリが引き継いだ位置) の WAL に「マーク」レコードを書き、そこに世代・tid エポック・各表の列数・索引数・行数を載せます。WAL を順に読むレプリカは、詰め直した tid を使うレコードより先に必ずマークに出会い、エポックが変わっていれば (あるいは表の構成や行数が合わなければ) 読み直します。

プライマリが落ちたときに別のサーバが引き継ぐ時間も同じだけ短くなります。
`cargo run --release --example coldstart [行数] [表の数] [s3]` で測れます (`s3` を付けると、1 リクエストごとに 20 ms + 1 本あたり 100 MB/s の転送時間を模擬します)。4 CPU での結果 (新しいレプリカが準備できるまで):

| データ (各表に主キーと索引 1 つ) | 変更前 | 変更後 |
|---|---|---|
| 100 万行・1 表 (メモリ上のストア) | 263 ms | 196 ms |
| 100 万行・4 表 (メモリ上のストア) | 251 ms | 105 ms |
| 400 万行・4 表 (メモリ上のストア) | 1.25 s | 0.48 s |
| 100 万行・1 表 (S3 相当の遅延) | 831 ms | 301 ms |
| 100 万行・4 表 (S3 相当の遅延) | 461 ms | 238 ms |
| 400 万行・4 表 (S3 相当の遅延) | 1.73 s | 0.56 s |

取得・復号・索引のパイプライン化と、制御レコードの写し (`control-latest`) を入れた前後 (同じ例。3 回の範囲):

| データ (各表に主キーと索引 1 つ) | 変更前 | 変更後 |
|---|---|---|
| 100 万行・1 表 (メモリ上のストア) | 143〜175 ms | 93〜111 ms |
| 100 万行・4 表 (メモリ上のストア) | 92〜115 ms | 71〜83 ms |
| 400 万行・4 表 (メモリ上のストア) | 403〜439 ms | 334〜416 ms |
| 100 万行・1 表 (S3 相当の遅延) | 254〜292 ms | 171〜190 ms |
| 100 万行・4 表 (S3 相当の遅延) | 189〜202 ms | 152〜158 ms |
| 400 万行・4 表 (S3 相当の遅延) | 555〜574 ms | 402〜457 ms |

前回のチェックポイントのあとに WAL オブジェクトが 252 個 (1.9 MB) あるときのコールドスタート (同じ例の最後。100 万行・4 表、S3 相当の遅延、`WAL_OBJECTS` で個数を変えられます):

| | ヒープを読んでから WAL を取得 | ヒープと WAL を並行して取得 |
|---|---|---|
| WAL なし | 279〜310 ms | 226〜257 ms |
| WAL オブジェクト 252 個 | 520〜549 ms | 298〜330 ms |

既存のレプリカがプライマリのチェックポイントをまたぐのにかかる時間と転送量 (同じ例の後半。表 4 つ、各チェックポイントの前に約 250 行を更新):

| データ | 変更前 (全体を読み直す) | 変更後 (WAL で続ける) |
|---|---|---|
| 100 万行 (メモリ上のストア) | 207 ms・47 MB | 1 ms・15 KB |
| 100 万行 (S3 相当の遅延) | 330 ms・47 MB | 102 ms・15 KB |
| 400 万行 (S3 相当の遅延) | 921 ms・188 MB | 106 ms・61 KB |

S3 相当の遅延での約 100 ms は、ほとんどが LIST・GET 数回分の往復時間 (各 20 ms) で、データ量によりません。

起動中のレプリカはまだポートを開かないため、ロードバランサの TCP ヘルスチェックはそのまま「準備ができた」合図になります。

### 仕組み

* **レプリカ**: 起動時に最新のチェックポイントを読み、そのあとは `--poll-interval` ごとにプライマリが書いた WAL を取り込みます (次の WAL オブジェクトを名前で GET し、LIST はしません)。1 つの WAL レコード (= 1 トランザクション) は丸ごと適用するので、途中までの状態は見えません。プライマリが新しいチェックポイントを書いても、WAL のマークにある tid エポックが同じなら WAL を当て続けます。tid を詰め直したチェックポイント (エポックが変わる) や、手元にない WAL がすでに消された場合 (自分の世代の制御レコードが消えていることで気づきます) だけ、最新のチェックポイントから読み直します。
* **書き込みの拒否**: レプリカへの書き込みは、PostgreSQL のホットスタンバイと同じく `25006 cannot execute INSERT in a read-only transaction` を返します。`SHOW transaction_read_only`、`pg_is_in_recovery()`、接続時の `in_hot_standby` / `default_transaction_read_only` でロールを判別できます。
* **振り分け**: libpq の複数ホスト指定がそのまま使えます。書き込みは `host=a,b,c target_session_attrs=read-write` でプライマリへ、読み取りは `target_session_attrs=prefer-standby load_balance_hosts=random` (libpq 16 以降) でレプリカへ分散できます。前段に TCP ロードバランサを置いてもかまいません。
* **フェイルオーバー**: プライマリが落ちたら、どこかで `--replica` なしで起動し直せば新しいプライマリになります。WAL と制御レコードは「既存なら失敗する」条件付き書き込み (`If-None-Match: *`) で作るため、旧プライマリが生きていても履歴を上書きできません。新しいプライマリは起動時に次の LSN を確保するので、旧プライマリは次の書き込みに失敗し、その時点でレプリカに切り替わります。
* **接続数の上限**: 上限を超えた接続には `FATAL 53300 sorry, too many clients already` を返して切断します。アクセスが急増してもスレッドとメモリを使い切って全体が落ちることはなく、あふれた分だけがエラーになります。

### 制約

* 書き込みはプライマリ 1 台に集まります。スケールアウトするのは読み取りだけです。
* レプリケーションは非同期です。レプリカには最大でおよそ `--poll-interval` の遅れがあり、プライマリに書いた直後にレプリカから読んでも見えないことがあります。
* オブジェクトストレージでは、コミットの遅延に PUT 1 回分 (数十 ms) が加わります。同時に来たコミットは 1 回の PUT にまとめます。
* チェックポイントはデータベース全体を書き出し、その間は他の処理を止めます。WAL が 16MB またはオブジェクト 500 個を超えると実行されます。レプリカが全体を読み直すのは、tid を詰め直したチェックポイントのときだけです。
* 起動時にデータベース全体をメモリに読み込みます。読み込みは並列化していますが、コールドスタートの時間とメモリ量はデータ量に比例します (目安は上の表)。
* フェンシングは、条件付き PUT に対応したストアが前提です (S3、R2、MinIO は対応)。ローカルディレクトリでは、プライマリは 1 プロセスだけにしてください。
* レプリカのポーリングごとに、何もなければ GET が 2 回、新しい WAL があれば LIST 1 回と新しい WAL オブジェクトの数だけの GET が発生します。台数と間隔に応じてリクエスト料金がかかります。
* 制御レコードの写し `control-latest` は、チェックポイントごとに PUT 1 回分増えます (上書きなので残るオブジェクトは 1 つです)。
* データ形式 5 (WAL のマーク) は、それより前のサーバでは開けません (起動時に `unsupported data format version 5` で止まります)。形式 4 までのデータはそのまま読め、次のチェックポイントで形式 5 になります。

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
* 集約 (OVER なし): `count`、`sum`、`avg`、`min`、`max`、`bool_and`、`bool_or`、`string_agg` (`DISTINCT` 付きも可)
* `BEGIN [ISOLATION LEVEL ...]`/`COMMIT`/`ROLLBACK`、`SAVEPOINT`/`RELEASE`/`ROLLBACK TO`、`SET`/`SHOW`、`EXPLAIN`
* 分離レベル: `READ COMMITTED` (既定) と `REPEATABLE READ`。後者はトランザクション全体で 1 つのスナップショットを使い、他のトランザクションが更新した行を書こうとすると `40001 could not serialize access due to concurrent update` を返します (`SERIALIZABLE` は同じ動作)
* 行ロック: `SELECT ... FOR UPDATE / FOR SHARE / FOR NO KEY UPDATE / FOR KEY SHARE` (ロックした行を更新しようとする他のトランザクションは、終了まで待ちます)
* `UPDATE ... FROM`、`DELETE ... USING`
* `COPY table [(columns)] FROM STDIN` / `COPY table | (query) TO STDOUT` (テキスト形式、CSV 形式、`HEADER`、`DELIMITER`、`NULL`、`QUOTE`)
* ウィンドウ関数: `row_number`、`rank`、`dense_rank`、`percent_rank`、`cume_dist`、`ntile`、`lag`、`lead`、`first_value`、`last_value`、`nth_value`、集約関数の `OVER`。`PARTITION BY`、`ORDER BY`、`ROWS` / `GROUPS` フレーム
* `LATERAL`、FROM 句の関数 (`generate_series`、`generate_subscripts`、`unnest`、`regexp_split_to_table`、`string_to_table`、`json_array_elements`、`json_each` など)、`WITH RECURSIVE`
* 日付と時刻: `date`、`time`、`timestamp`、`timestamptz`、`interval` (リテラル、算術、比較、`extract`/`date_part`、`date_trunc`、`age`、`to_char`、`to_date`、`to_timestamp`、`make_*`、`AT TIME ZONE`、`now()` など)
* `bytea`、`json`/`jsonb` (`->`、`->>`、`#>`、`#>>`、`@>`、`<@`、`?`、`jsonb_set`、`to_jsonb`、`json_build_object` など)、配列 (`ARRAY[...]`、添字とスライス、`||`、`ANY`/`ALL`、`@>`、`&&`、`array_*`、`unnest`、`ARRAY(subquery)`)
* 正規表現: `~`、`~*`、`!~`、`!~*`、`regexp_replace`、`regexp_match(es)`、`regexp_split_to_array`、`regexp_count`、`substring(text from pattern)` (自前のバックトラック方式のエンジン)
* `format`、`overlay`、`encode`/`decode`、`sha256` など (`funcs.rs`)
* システムカタログ: `pg_class`、`pg_attribute`、`pg_index`、`pg_constraint`、`pg_type`、`pg_namespace`、`pg_tables`、`pg_indexes`、`information_schema.tables` / `columns` など。psql の `\d`、`\d+`、`\dt`、`\di`、`\dn`、`\l`、`\du` が動きます
* 認証と暗号化: `--password` による SCRAM-SHA-256、`--ssl-cert` / `--ssl-key` による TLS (`cargo build --features tls`、rustls を使います。既定のビルドは依存なしのままです)
* エラーは PostgreSQL と同じ SQLSTATE コードとメッセージで返します (例: `23505 duplicate key value violates unique constraint "t_pkey"`)

## テスト

PostgreSQL 本体の regress テストは使わず、このプロジェクト用に独自のテストを書いています。

```sh
cargo test
```

* `tests/new_features.rs`: ウィンドウ関数、LATERAL、日付時刻、配列・json・正規表現、SAVEPOINT、REPEATABLE READ と行ロック、`UPDATE ... FROM`、カタログ、`COPY`
* `tests/queries.rs`: SQL の動作 (演算、NULL の三値論理、結合、集約、サブクエリ、制約、トランザクション、並行セッションの MVCC)
* `tests/durability.rs`: WAL の再生、チェックポイント (tid の詰め直しを含む)、書きかけの WAL、ロールバックした DDL
* `tests/parallel_scan.rs`: 並列スキャン・部分集約・並列ハッシュ結合・DISTINCT・ソート・IN (サブクエリ) の結果が 1 スレッドのときと同じこと (行とグループの順序、numeric の桁数、min/max の同値、同順位の行の順序、エラー、MVCC の可視性)
* `tests/index_order.rs`: インデックスのある整数列の `ORDER BY ... LIMIT` と `min`/`max` (索引を順にたどる経路) が、索引のない同じ表と同じ行・順序を返すこと (NULL の位置、同じキーの行の順序、MVCC の可視性)
* `tests/int_groups.rs`, `tests/int_distinct.rs`: 整数キー 1 つの GROUP BY と DISTINCT の高速経路が、一般の経路と同じ行・順序・エラーを返すこと (1 スレッドと 4 スレッド)
* `tests/fast_paths.rs`: 高速化した実行経路 (インデックスの範囲検索と IN リスト、IN (サブクエリ) のハッシュ化、上位 N 件のソート、整数キーの基数ソート、numeric の i128 高速経路、整数式の評価、ハッシュのキー、結合の列の省略、UPDATE の一意性検査、読み取りの並行実行、グループコミット)
* `tests/scaling.rs`: オブジェクトストレージ上での再起動、レプリカの追従 (チェックポイントをまたぐ場合を含む)、並行読み取りの一貫性、二重プライマリのフェンシング、接続数の上限、セグメントに分けたチェックポイントを並列に読み込んだ結果 (索引を含む) がプライマリと同じこと、10 台のレプリカがチェックポイントを読み直さずにまたげること (ヒープの GET 数で確認)、新しいレプリカがヒープの読み込みと並行して WAL を取得すること、tid を詰め直したときだけ読み直すこと、待機中のレプリカのポーリングが LIST なしの GET 2 回で済み、新しい WAL があっても LIST は 1 回であること、新しいプライマリのマークを越えて追従できること、新しいレプリカが制御レコードを LIST せずに起動し、写しが古いときや壊れているときも最新のチェックポイントを読むこと
* `tests/s3_store.rs`: S3 クライアント (`cargo test --features s3` で実行)。SigV4 署名を検証する S3 互換のテスト用サーバに対して、条件付き PUT、一覧のページング、リトライ、データベース全体の動作を確認
* 各モジュール内の単体テスト (字句解析、構文解析、ページ形式、可視性判定、CRC、MD5、numeric のバイナリ形式など)

## 今後の予定 (未対応の機能)

次の機能はまだありません。

1. ストレージ: バッファマネージャとページ単位の差分書き込み、TOAST (起動時にデータ全体をメモリに読み込む設計のままです)
2. コストベースのオプティマイザ (結合順序は FROM 句の並びのまま。統計情報もありません)
3. SERIALIZABLE の述語ロック (SSI)。`SERIALIZABLE` は `REPEATABLE READ` と同じ動作です
4. 一部の細かい制限 (下の「制限」を参照)

### 制限

* `SELECT ... FOR UPDATE` は単一の表への問い合わせだけに対応します (結合・`GROUP BY`・`DISTINCT` と一緒だと `0A000`)。`NOWAIT`/`SKIP LOCKED` は受け付けません。`LIMIT` 付きでも、条件に合う全行をロックします
* select 句の集合返却関数 (`select generate_series(1,3)`) は 1 つだけ対応します
* ウィンドウ関数の `RANGE` フレームは `UNBOUNDED`/`CURRENT ROW` のみです
* `COPY` はテキスト形式と CSV 形式の `STDIN`/`STDOUT` だけです (ファイル・`PROGRAM`・バイナリ形式なし)。簡易クエリのプロトコルでのみ動きます
* `row(...)` は `record` 型ではなく、`text` として扱います (比較は要素ごとに展開します)
* `::regclass` は表名ではなく OID の数値だけを受け付けます
* カタログ (`pg_catalog`、`information_schema`) は読み取り専用の仮想的な表で、psql の `\d`、`\dt`、`\di`、`\dn`、`\l`、`\du` が使える範囲です。スキーマ名は無視します (public だけ)
* `SET TRANSACTION ISOLATION LEVEL` は最初の問い合わせの前だけ使えます。`READ UNCOMMITTED` は `READ COMMITTED` と同じです
