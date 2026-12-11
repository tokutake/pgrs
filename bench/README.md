# 処理速度の比較 (pgrs と PostgreSQL)

`src/bin/pgrs-bench.rs` は、PostgreSQL のワイヤプロトコルを直接話す小さなクライアントです。
同じクライアント・同じデータ・同じ SQL で、pgrs と PostgreSQL の速さを比べます。
ワークロードはこのプロジェクト用に書いたもので、PostgreSQL のテストや pgbench のスクリプトは使っていません。

## 実行方法

```sh
cargo build --release
# pgrs (ディスクに保存するモード。コミットごとに WAL を fsync)
./target/release/pgrs -D /tmp/pgrsdata -p 55500 &
# PostgreSQL 16 (initdb の既定設定のまま。fsync=on, synchronous_commit=on, shared_buffers=128MB)
createdb -h 127.0.0.1 -p 55433 -U postgres bench
./target/release/pgrs-bench \
    --target pgrs=127.0.0.1:55500 \
    --target PostgreSQL=127.0.0.1:55433/bench \
    --sizes 10000,100000 --clients 1,4,16,32 --seconds 5 --out bench/RESULTS-tables.md
```

* 最初の `--target` が基準で、表の最後の列は「基準が何倍遅いか」です (1 より大きいと基準のほうが遅い)。
* 時間は 3 回の中央値で、1 回目の前に空実行を 1 回しています。同時実行は指定した秒数のあいだの TPS です。
* データは乱数の種を固定して作るので、どちらのサーバーにも同じデータが入ります。

## ワークロード

| 名前 | 内容 |
|---|---|
| 一括INSERT | 1000 行ずつの複数行 INSERT (1 文 = 1 トランザクション) |
| 1行INSERT ×500 | 自動コミットの 1 行 INSERT。コミットごとの fsync の速さ |
| 主キー検索 | `where id = ?` を 2000 回 (単純クエリと、プリペアド文) |
| 全件スキャン+条件 | 剰余や等号の条件で全件を見る。件数だけ返すものと、行を返すもの |
| LIKE検索 | `note like '%99%'` |
| 結合 | 大きい表と 100 行の表のハッシュ結合+集計、大きい表どうしの結合 |
| 集約 | 100 グループと多数グループの GROUP BY |
| ソート | 上位 10 件 (`order by ... limit 10`) と全件ソート |
| DISTINCT | 5 万種類の値の重複除去 |
| 相関サブクエリ | `exists (select ... where t.cat = d.id ...)` |
| UPDATE | 全体の 10% の行を更新 |
| 同時実行 | 4 接続で、2 行更新+参照+履歴 INSERT のトランザクション、または主キー参照のみ |

## 通信を含まない測定

`examples/microbench.rs` は、上と同じデータとクエリをプロセス内で (ネットワークを通さずに) 実行し、実行器だけの時間を測ります。
プロファイラ (valgrind --tool=callgrind など) と組み合わせて、どこに時間がかかっているかを調べるのに使います。

```sh
cargo run --release --example microbench            # 10 万行、全クエリ
cargo run --release --example microbench 20000 sort # 2 万行、名前に sort を含むクエリだけ
```
