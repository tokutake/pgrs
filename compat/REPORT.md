# pgrs と PostgreSQL の出力比較

クライアント: psql (PostgreSQL) 16.15 (Ubuntu 16.15-0ubuntu0.24.04.1)。各文の psql 出力(結果表・コマンドタグ・NOTICE・ERROR)を文字列として比較。

* 完全一致: 出力が1文字も違わない
* 位置情報のみ差: PostgreSQL がエラーに付ける `LINE n:` とキャレット行を除くと一致

| 分類 | 文の数 | 完全一致 | 位置情報のみ差 | 不一致 | 一致率(完全) | 一致率(位置情報を除く) |
|---|---:|---:|---:|---:|---:|---:|
| 定数と算術演算 | 28 | 24 | 0 | 4 | 85.7% | 85.7% |
| 浮動小数点とnumericの表示 | 29 | 21 | 0 | 8 | 72.4% | 72.4% |
| NULLと三値論理 | 24 | 24 | 0 | 0 | 100.0% | 100.0% |
| 文字列と文字列関数 | 28 | 27 | 0 | 1 | 96.4% | 96.4% |
| 型と型変換 | 28 | 25 | 0 | 3 | 89.3% | 89.3% |
| DDL | 54 | 53 | 0 | 1 | 98.1% | 98.1% |
| INSERT/UPDATE/DELETE | 48 | 48 | 0 | 0 | 100.0% | 100.0% |
| 制約とエラー | 44 | 35 | 0 | 9 | 79.5% | 79.5% |
| SELECTの基本(WHERE/ORDER BY/LIMIT/DISTINCT) | 44 | 43 | 0 | 1 | 97.7% | 97.7% |
| 集約とGROUP BY | 30 | 29 | 0 | 1 | 96.7% | 96.7% |
| 結合 | 31 | 31 | 0 | 0 | 100.0% | 100.0% |
| サブクエリとCTE | 31 | 29 | 0 | 2 | 93.5% | 93.5% |
| 集合演算 | 17 | 13 | 0 | 4 | 76.5% | 76.5% |
| トランザクション | 41 | 40 | 0 | 1 | 97.6% | 97.6% |
| 設定・EXPLAIN・その他 | 15 | 13 | 0 | 2 | 86.7% | 86.7% |
| 未実装の機能(参考) | 28 | 2 | 0 | 26 | 7.1% | 7.1% |
| **既存機能の合計(未実装分類を除く)** | 492 | 455 | 0 | 37 | 92.5% | 92.5% |
| **全体** | 520 | 457 | 0 | 63 | 87.9% | 87.9% |

## 完全一致しなかった文の詳細

### 定数と算術演算 (`01_literals_arith.sql`)

**#3** (不一致) `select 2 ^ 10, 2 ^ 0.5;`

PostgreSQL:
```
 ?column? |      ?column?      
----------+--------------------
     1024 | 1.4142135623730950
(1 row)
```
pgrs:
```
 ?column? |      ?column?      
----------+--------------------
     1024 | 1.4142135623730951
(1 row)
```

**#7** (不一致) `select 7.0 / 2, 1 / 3.0, 10::numeric / 4;`

PostgreSQL:
```
      ?column?      |        ?column?        |      ?column?      
--------------------+------------------------+--------------------
 3.5000000000000000 | 0.33333333333333333333 | 2.5000000000000000
(1 row)
```
pgrs:
```
      ?column?      |      ?column?      |      ?column?      
--------------------+--------------------+--------------------
 3.5000000000000000 | 0.3333333333333333 | 2.5000000000000000
(1 row)
```

**#19** (不一致) `select 1e3, 1.5e-3, 1e100;`

PostgreSQL:
```
 ?column? | ?column? |                                               ?column?                                                
----------+----------+-------------------------------------------------------------------------------------------------------
     1000 |   0.0015 | 10000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000
(1 row)
```
pgrs:
```
 ?column? | ?column? | ?column? 
----------+----------+----------
     1000 |   0.0015 |   1e+100
(1 row)
```

**#20** (不一致) `select 0.000001, 123456789.123456789;`

PostgreSQL:
```
 ?column? |      ?column?       
----------+---------------------
 0.000001 | 123456789.123456789
(1 row)
```
pgrs:
```
 ?column? |      ?column?       
----------+---------------------
 0.000001 | 123456789.123456791
(1 row)
```

### 浮動小数点とnumericの表示 (`02_float_numeric.sql`)

**#6** (不一致) `select (-0.0)::float8;`

PostgreSQL:
```
 float8 
--------
      0
(1 row)
```
pgrs:
```
 float8 
--------
     -0
(1 row)
```

**#12** (不一致) `select 10::numeric / 3;`

PostgreSQL:
```
      ?column?      
--------------------
 3.3333333333333333
(1 row)
```
pgrs:
```
      ?column?      
--------------------
 3.3333333333333335
(1 row)
```

**#13** (不一致) `select 1::numeric / 7;`

PostgreSQL:
```
        ?column?        
------------------------
 0.14285714285714285714
(1 row)
```
pgrs:
```
      ?column?      
--------------------
 0.1428571428571428
(1 row)
```

**#14** (不一致) `select 22::numeric / 7 * 7;`

PostgreSQL:
```
      ?column?       
---------------------
 22.0000000000000003
(1 row)
```
pgrs:
```
      ?column?       
---------------------
 22.0000000000000000
(1 row)
```

**#15** (不一致) `select 100000::numeric / 3;`

PostgreSQL:
```
      ?column?      
--------------------
 33333.333333333333
(1 row)
```
pgrs:
```
      ?column?      
--------------------
 33333.333333333336
(1 row)
```

**#16** (不一致) `select 1.0 / 3 * 3;`

PostgreSQL:
```
        ?column?        
------------------------
 0.99999999999999999999
(1 row)
```
pgrs:
```
      ?column?      
--------------------
 1.0000000000000000
(1 row)
```

**#19** (不一致) `select 12345678901234567890::numeric;`

PostgreSQL:
```
       numeric        
----------------------
 12345678901234567890
(1 row)
```
pgrs:
```
       numeric        
----------------------
 12345678901234567168
(1 row)
```

**#20** (不一致) `select 0.1 + 0.2 = 0.3;`

PostgreSQL:
```
 ?column? 
----------
 t
(1 row)
```
pgrs:
```
 ?column? 
----------
 f
(1 row)
```

### 文字列と文字列関数 (`04_strings.sql`)

**#23** (不一致) `select 'abc'::varchar(2), 'abc'::char(5) || '|', 'ab'::char(1);`

PostgreSQL:
```
 varchar | ?column? | bpchar 
---------+----------+--------
 ab      | abc|     | a
(1 row)
```
pgrs:
```
 varchar | ?column? | bpchar 
---------+----------+--------
 ab      | a    |   | a
(1 row)
```

### 型と型変換 (`05_casts.sql`)

**#4** (不一致) `select 2.5::float8::int, 3.5::float8::int;`

PostgreSQL:
```
 int4 | int4 
------+------
    2 |    4
(1 row)
```
pgrs:
```
 int4 | int4 
------+------
    3 |    4
(1 row)
```

**#5** (不一致) `select '3000000000'::int;`

PostgreSQL:
```
ERROR:  value "3000000000" is out of range for type integer
LINE 1: select '3000000000'::int;
               ^
```
pgrs:
```
ERROR:  integer out of range
LINE 1: select '3000000000'::int;
               ^
```

**#11** (不一致) `select 1.5::text, 100::text || 'x', true::text;`

PostgreSQL:
```
 text | ?column? | text 
------+----------+------
 1.5  | 100x     | true
(1 row)
```
pgrs:
```
 text | ?column? | text 
------+----------+------
 1.5  | 100x     | t
(1 row)
```

### DDL (`06_ddl.sql`)

**#49** (不一致) `select col from "Mixed";`

PostgreSQL:
```
ERROR:  column "col" does not exist
LINE 1: select col from "Mixed";
               ^
HINT:  Perhaps you meant to reference the column "Mixed.Col".
```
pgrs:
```
ERROR:  column "col" does not exist
LINE 1: select col from "Mixed";
               ^
```

### 制約とエラー (`08_constraints_errors.sql`)

**#4** (不一致) `insert into c values (3, 'c@x', null);`

PostgreSQL:
```
ERROR:  null value in column "age" of relation "c" violates not-null constraint
DETAIL:  Failing row contains (3, c@x, null).
```
pgrs:
```
ERROR:  null value in column "age" of relation "c" violates not-null constraint
```

**#5** (不一致) `insert into c (id, email) values (3, 'c@x');`

PostgreSQL:
```
ERROR:  null value in column "age" of relation "c" violates not-null constraint
DETAIL:  Failing row contains (3, c@x, null).
```
pgrs:
```
ERROR:  null value in column "age" of relation "c" violates not-null constraint
```

**#6** (不一致) `insert into c values (4, 'waytoolongemail', 1);`

PostgreSQL:
```
ERROR:  value too long for type character varying(10)
```
pgrs:
```
INSERT 0 1
```

**#8** (不一致) `insert into c values (null, 'z', 1);`

PostgreSQL:
```
ERROR:  null value in column "id" of relation "c" violates not-null constraint
DETAIL:  Failing row contains (null, z, 1).
```
pgrs:
```
ERROR:  null value in column "id" of relation "c" violates not-null constraint
```

**#10** (不一致) `update c set age = null where id = 1;`

PostgreSQL:
```
ERROR:  null value in column "age" of relation "c" violates not-null constraint
DETAIL:  Failing row contains (1, a@x, null).
```
pgrs:
```
ERROR:  null value in column "age" of relation "c" violates not-null constraint
```

**#12** (不一致) `select count(*) from c;`

PostgreSQL:
```
 count 
-------
     3
(1 row)
```
pgrs:
```
 count 
-------
     4
(1 row)
```

**#21** (不一致) `select sum('a');`

PostgreSQL:
```
ERROR:  function sum(unknown) is not unique
LINE 1: select sum('a');
               ^
HINT:  Could not choose a best candidate function. You might need to add explicit type casts.
```
pgrs:
```
ERROR:  invalid input syntax for type numeric: "a"
LINE 1: select sum('a');
                   ^
```

**#29** (不一致) `select * from c where count(*) > 1;`

PostgreSQL:
```
ERROR:  aggregate functions are not allowed in WHERE
LINE 1: select * from c where count(*) > 1;
                              ^
```
pgrs:
```
ERROR:  aggregate functions are not allowed in this context
LINE 1: select * from c where count(*) > 1;
                              ^
```

**#37** (不一致) `select 1 union select 'a';`

PostgreSQL:
```
ERROR:  invalid input syntax for type integer: "a"
LINE 1: select 1 union select 'a';
                              ^
```
pgrs:
```
ERROR:  UNION types integer and text cannot be matched
```

### SELECTの基本(WHERE/ORDER BY/LIMIT/DISTINCT) (`09_select.sql`)

**#28** (不一致) `select emp.name from emp e;`

PostgreSQL:
```
ERROR:  invalid reference to FROM-clause entry for table "emp"
LINE 1: select emp.name from emp e;
               ^
HINT:  Perhaps you meant to reference the table alias "e".
```
pgrs:
```
ERROR:  missing FROM-clause entry for table "emp"
LINE 1: select emp.name from emp e;
               ^
```

### 集約とGROUP BY (`10_aggregates.sql`)

**#21** (不一致) `select dept, sum(salary) filter (where id > 1) from emp group by dept;`

PostgreSQL:
```
 dept  | sum 
-------+-----
       |  70
 eng   | 100
 sales | 175
(3 rows)
```
pgrs:
```
 dept  | sum 
-------+-----
 eng   | 100
 sales | 175
       |  70
(3 rows)
```

### サブクエリとCTE (`12_subqueries.sql`)

**#24** (不一致) `with recursive r(n) as (select 1 union all select n + 1 from r where n < 3) select * from r;`

PostgreSQL:
```
 n 
---
 1
 2
 3
(3 rows)
```
pgrs:
```
ERROR:  WITH RECURSIVE is not supported yet
```

**#29** (不一致) `select * from (select 1);`

PostgreSQL:
```
 ?column? 
----------
        1
(1 row)
```
pgrs:
```
ERROR:  subquery in FROM must have an alias
```

### 集合演算 (`13_setops.sql`)

**#8** (不一致) `select 1 as a union select 2 order by a + 1;`

PostgreSQL:
```
ERROR:  invalid UNION/INTERSECT/EXCEPT ORDER BY clause
LINE 1: select 1 as a union select 2 order by a + 1;
                                              ^
DETAIL:  Only result column names can be used, not expressions or functions.
HINT:  Add the expression/function to every SELECT, or move the UNION into a FROM clause.
```
pgrs:
```
 a 
---
 1
 2
(2 rows)
```

**#10** (不一致) `select null union select 1 order by 1;`

PostgreSQL:
```
 ?column? 
----------
        1
         
(2 rows)
```
pgrs:
```
ERROR:  UNION types text and integer cannot be matched
```

**#12** (不一致) `select 1 union select 'x';`

PostgreSQL:
```
ERROR:  invalid input syntax for type integer: "x"
LINE 1: select 1 union select 'x';
                              ^
```
pgrs:
```
ERROR:  UNION types integer and text cannot be matched
```

**#16** (不一致) `select x from (values (1), (null), (null)) v(x) union select null order by 1;`

PostgreSQL:
```
 x 
---
 1
  
(2 rows)
```
pgrs:
```
ERROR:  UNION types integer and text cannot be matched
```

### トランザクション (`14_transactions.sql`)

**#28** (不一致) `start transaction;`

PostgreSQL:
```
START TRANSACTION
```
pgrs:
```
BEGIN
```

### 設定・EXPLAIN・その他 (`15_misc.sql`)

**#6** (不一致) `show datestyle;`

PostgreSQL:
```
 DateStyle 
-----------
 ISO, MDY
(1 row)
```
pgrs:
```
 datestyle 
-----------
 ISO, MDY
(1 row)
```

**#14** (不一致) `select length(gen_random_uuid());`

PostgreSQL:
```
ERROR:  function length(uuid) does not exist
LINE 1: select length(gen_random_uuid());
               ^
HINT:  No function matches the given name and argument types. You might need to add explicit type casts.
```
pgrs:
```
 length 
--------
     36
(1 row)
```

### 未実装の機能(参考) (`90_unimplemented.sql`)

**#0** (不一致) `select now() is not null;`

PostgreSQL:
```
 ?column? 
----------
 t
(1 row)
```
pgrs:
```
ERROR:  function now() does not exist
LINE 1: select now() is not null;
               ^
HINT:  No function matches the given name and argument types. You might need to add explicit type casts.
```

**#1** (不一致) `select date '2024-01-15' + 1;`

PostgreSQL:
```
  ?column?  
------------
 2024-01-16
(1 row)
```
pgrs:
```
ERROR:  syntax error at or near "'2024-01-15'"
LINE 1: select date '2024-01-15' + 1;
                    ^
```

**#2** (不一致) `select '2024-01-15'::date;`

PostgreSQL:
```
    date    
------------
 2024-01-15
(1 row)
```
pgrs:
```
ERROR:  type "date" does not exist
```

**#3** (不一致) `select interval '1 day';`

PostgreSQL:
```
 interval 
----------
 1 day
(1 row)
```
pgrs:
```
ERROR:  syntax error at or near "'1 day'"
LINE 1: select interval '1 day';
                        ^
```

**#4** (不一致) `select extract(year from date '2024-03-01');`

PostgreSQL:
```
 extract 
---------
    2024
(1 row)
```
pgrs:
```
ERROR:  date/time types are not supported yet
LINE 1: select extract(year from date '2024-03-01');
               ^
```

**#5** (不一致) `select row_number() over () from (values (1), (2)) v(x);`

PostgreSQL:
```
 row_number 
------------
          1
          2
(2 rows)
```
pgrs:
```
ERROR:  OVER clause is not supported yet
LINE 1: select row_number() over () from (values (1), (2)) v(x);
                            ^
```

**#6** (不一致) `select x, sum(x) over (order by x) from (values (1), (2), (3)) v(x);`

PostgreSQL:
```
 x | sum 
---+-----
 1 |   1
 2 |   3
 3 |   6
(3 rows)
```
pgrs:
```
ERROR:  OVER clause is not supported yet
LINE 1: select x, sum(x) over (order by x) from (values (1), (2), (3...
                         ^
```

**#7** (不一致) `select array[1, 2, 3];`

PostgreSQL:
```
  array  
---------
 {1,2,3}
(1 row)
```
pgrs:
```
ERROR:  syntax error at or near "["
LINE 1: select array[1, 2, 3];
                    ^
```

**#8** (不一致) `select '{"a": 1}'::json;`

PostgreSQL:
```
   json   
----------
 {"a": 1}
(1 row)
```
pgrs:
```
ERROR:  type "json" does not exist
```

**#9** (不一致) `select '{"a": 1}'::jsonb -> 'a';`

PostgreSQL:
```
 ?column? 
----------
 1
(1 row)
```
pgrs:
```
ERROR:  type "jsonb" does not exist
```

**#10** (不一致) `select '\x41'::bytea;`

PostgreSQL:
```
 bytea 
-------
 \x41
(1 row)
```
pgrs:
```
ERROR:  type "bytea" does not exist
```

**#11** (不一致) `select 'abc' ~ 'b';`

PostgreSQL:
```
 ?column? 
----------
 t
(1 row)
```
pgrs:
```
ERROR:  operator does not exist: ~
LINE 1: select 'abc' ~ 'b';
                     ^
```

**#12** (不一致) `select regexp_replace('abc', 'b', 'x');`

PostgreSQL:
```
 regexp_replace 
----------------
 axc
(1 row)
```
pgrs:
```
ERROR:  function regexp_replace(unknown, unknown, unknown) does not exist
LINE 1: select regexp_replace('abc', 'b', 'x');
               ^
HINT:  No function matches the given name and argument types. You might need to add explicit type casts.
```

**#13** (不一致) `select generate_series(1, 3);`

PostgreSQL:
```
 generate_series 
-----------------
               1
               2
               3
(3 rows)
```
pgrs:
```
ERROR:  function generate_series(integer, integer) does not exist
LINE 1: select generate_series(1, 3);
               ^
HINT:  No function matches the given name and argument types. You might need to add explicit type casts.
```

**#14** (不一致) `select * from generate_series(1, 3);`

PostgreSQL:
```
 generate_series 
-----------------
               1
               2
               3
(3 rows)
```
pgrs:
```
ERROR:  syntax error at or near "("
LINE 1: select * from generate_series(1, 3);
                                     ^
```

**#15** (不一致) `select x from (values (1), (2)) v(x) where x = any (array[1]);`

PostgreSQL:
```
 x 
---
 1
(1 row)
```
pgrs:
```
ERROR:  syntax error at or near "array"
LINE 1: ...lect x from (values (1), (2)) v(x) where x = any (array[1]);
                                                             ^
```

**#16** (不一致) `select count(*) from pg_catalog.pg_class where relname = 'nothing';`

PostgreSQL:
```
 count 
-------
     0
(1 row)
```
pgrs:
```
ERROR:  relation "pg_class" does not exist
LINE 1: select count(*) from pg_catalog.pg_class where relname = 'no...
                             ^
```

**#17** (不一致) `select table_name from information_schema.tables where table_schema = 'nothing';`

PostgreSQL:
```
 table_name 
------------
(0 rows)
```
pgrs:
```
ERROR:  relation "tables" does not exist
LINE 1: select table_name from information_schema.tables where table...
                               ^
```

**#18** (不一致) `select format('%s-%s', 'a', 'b');`

PostgreSQL:
```
 format 
--------
 a-b
(1 row)
```
pgrs:
```
ERROR:  function format(unknown, unknown, unknown) does not exist
LINE 1: select format('%s-%s', 'a', 'b');
               ^
HINT:  No function matches the given name and argument types. You might need to add explicit type casts.
```

**#19** (不一致) `select to_char(1234.5, '9999.99');`

PostgreSQL:
```
 to_char  
----------
  1234.50
(1 row)
```
pgrs:
```
ERROR:  function to_char(numeric, unknown) does not exist
LINE 1: select to_char(1234.5, '9999.99');
               ^
HINT:  No function matches the given name and argument types. You might need to add explicit type casts.
```

**#20** (不一致) `select 'a'::text collate "C";`

PostgreSQL:
```
 text 
------
 a
(1 row)
```
pgrs:
```
ERROR:  syntax error at or near "collate"
LINE 1: select 'a'::text collate "C";
                         ^
```

**#21** (不一致) `select 1 from (values (1)) v(x), lateral (select x) s;`

PostgreSQL:
```
 ?column? 
----------
        1
(1 row)
```
pgrs:
```
ERROR:  syntax error at or near "("
LINE 1: select 1 from (values (1)) v(x), lateral (select x) s;
                                                 ^
```

**#23** (不一致) `update up set a = 1 from (select 1) s;`

PostgreSQL:
```
UPDATE 0
```
pgrs:
```
ERROR:  syntax error at or near "from"
LINE 1: update up set a = 1 from (select 1) s;
                            ^
```

**#24** (不一致) `savepoint s1;`

PostgreSQL:
```
ERROR:  SAVEPOINT can only be used in transaction blocks
```
pgrs:
```
ERROR:  syntax error at or near "savepoint"
LINE 1: savepoint s1;
        ^
```

**#26** (不一致) `select row(1, 2);`

PostgreSQL:
```
  row  
-------
 (1,2)
(1 row)
```
pgrs:
```
ERROR:  function row(integer, integer) does not exist
LINE 1: select row(1, 2);
               ^
HINT:  No function matches the given name and argument types. You might need to add explicit type casts.
```

**#27** (不一致) `select (1, 2) = (1, 2);`

PostgreSQL:
```
 ?column? 
----------
 t
(1 row)
```
pgrs:
```
ERROR:  row constructors are not supported yet
LINE 1: select (1, 2) = (1, 2);
               ^
```
