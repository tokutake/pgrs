# pgrs と PostgreSQL の出力比較

クライアント: psql (PostgreSQL) 16.15 (Ubuntu 16.15-0ubuntu0.24.04.1)。各文の psql 出力(結果表・コマンドタグ・NOTICE・ERROR)を文字列として比較。

* 完全一致: 出力が1文字も違わない
* 位置情報のみ差: PostgreSQL がエラーに付ける `LINE n:` とキャレット行を除くと一致

| 分類 | 文の数 | 完全一致 | 位置情報のみ差 | 不一致 | 一致率(完全) | 一致率(位置情報を除く) |
|---|---:|---:|---:|---:|---:|---:|
| 定数と算術演算 | 28 | 24 | 0 | 4 | 85.7% | 85.7% |
| 浮動小数点とnumericの表示 | 29 | 19 | 0 | 10 | 65.5% | 65.5% |
| NULLと三値論理 | 24 | 24 | 0 | 0 | 100.0% | 100.0% |
| 文字列と文字列関数 | 28 | 24 | 1 | 3 | 85.7% | 89.3% |
| 型と型変換 | 28 | 13 | 9 | 6 | 46.4% | 78.6% |
| DDL | 54 | 46 | 4 | 4 | 85.2% | 92.6% |
| INSERT/UPDATE/DELETE | 48 | 34 | 8 | 6 | 70.8% | 87.5% |
| 制約とエラー | 44 | 13 | 20 | 11 | 29.5% | 75.0% |
| SELECTの基本(WHERE/ORDER BY/LIMIT/DISTINCT) | 44 | 43 | 0 | 1 | 97.7% | 97.7% |
| 集約とGROUP BY | 30 | 27 | 2 | 1 | 90.0% | 96.7% |
| 結合 | 31 | 29 | 1 | 1 | 93.5% | 96.8% |
| サブクエリとCTE | 31 | 25 | 1 | 5 | 80.6% | 83.9% |
| 集合演算 | 17 | 12 | 1 | 4 | 70.6% | 76.5% |
| トランザクション | 41 | 39 | 1 | 1 | 95.1% | 97.6% |
| 設定・EXPLAIN・その他 | 15 | 12 | 0 | 3 | 80.0% | 80.0% |
| 未実装の機能(参考) | 28 | 1 | 1 | 26 | 3.6% | 7.1% |
| **既存機能の合計(未実装分類を除く)** | 492 | 384 | 48 | 60 | 78.0% | 87.8% |
| **全体** | 520 | 385 | 49 | 86 | 74.0% | 83.5% |

## 不一致の詳細

### 定数と算術演算 (`01_literals_arith.sql`)

**#3** `select 2 ^ 10, 2 ^ 0.5;`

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

**#7** `select 7.0 / 2, 1 / 3.0, 10::numeric / 4;`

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

**#19** `select 1e3, 1.5e-3, 1e100;`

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

**#20** `select 0.000001, 123456789.123456789;`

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

**#3** `select 'NaN'::float8, 'Infinity'::float8, '-Infinity'::float8;`

PostgreSQL:
```
 float8 |  float8  |  float8   
--------+----------+-----------
    NaN | Infinity | -Infinity
(1 row)
```
pgrs:
```
 ?column? | ?column? | ?column?  
----------+----------+-----------
      NaN | Infinity | -Infinity
(1 row)
```

**#6** `select (-0.0)::float8;`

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

**#12** `select 10::numeric / 3;`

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

**#13** `select 1::numeric / 7;`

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

**#14** `select 22::numeric / 7 * 7;`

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

**#15** `select 100000::numeric / 3;`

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

**#16** `select 1.0 / 3 * 3;`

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

**#19** `select 12345678901234567890::numeric;`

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

**#20** `select 0.1 + 0.2 = 0.3;`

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

**#27** `select 'nan'::numeric;`

PostgreSQL:
```
 numeric 
---------
     NaN
(1 row)
```
pgrs:
```
 ?column? 
----------
      NaN
(1 row)
```

### 文字列と文字列関数 (`04_strings.sql`)

**#4** `select substring('postgres' from 2 for 3), substring('postgres' from 5), substring('postgres', 2, 3);`

PostgreSQL:
```
 substring | substring | substring 
-----------+-----------+-----------
 ost       | gres      | ost
(1 row)
```
pgrs:
```
 substr | substr | substr 
--------+--------+--------
 ost    | gres   | ost
(1 row)
```

**#6** `select position('gre' in 'postgres'), strpos('postgres', 'x');`

PostgreSQL:
```
 position | strpos 
----------+--------
        5 |      0
(1 row)
```
pgrs:
```
 strpos | strpos 
--------+--------
      5 |      0
(1 row)
```

**#23** `select 'abc'::varchar(2), 'abc'::char(5) || '|', 'ab'::char(1);`

PostgreSQL:
```
 varchar | ?column? | bpchar 
---------+----------+--------
 ab      | abc|     | a
(1 row)
```
pgrs:
```
 ?column? | ?column? | ?column? 
----------+----------+----------
 ab       | abc  |   | a
(1 row)
```

### 型と型変換 (`05_casts.sql`)

**#0** `select '42'::int + 1, '  42  '::int;`

PostgreSQL:
```
 ?column? | int4 
----------+------
       43 |   42
(1 row)
```
pgrs:
```
 ?column? | ?column? 
----------+----------
       43 |       42
(1 row)
```

**#4** `select 2.5::float8::int, 3.5::float8::int;`

PostgreSQL:
```
 int4 | int4 
------+------
    2 |    4
(1 row)
```
pgrs:
```
 float8 | float8 
--------+--------
      3 |      4
(1 row)
```

**#5** `select '3000000000'::int;`

PostgreSQL:
```
ERROR:  value "3000000000" is out of range for type integer
LINE 1: select '3000000000'::int;
               ^
```
pgrs:
```
ERROR:  integer out of range
```

**#8** `select 'true'::boolean, 'f'::bool, 'yes'::bool, 'off'::bool, '1'::bool;`

PostgreSQL:
```
 bool | bool | bool | bool | bool 
------+------+------+------+------
 t    | f    | t    | f    | t
(1 row)
```
pgrs:
```
 ?column? | ?column? | ?column? | ?column? | ?column? 
----------+----------+----------+----------+----------
 t        | f        | t        | f        | t
(1 row)
```

**#11** `select 1.5::text, 100::text || 'x', true::text;`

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

**#12** `select cast(1 as text), cast('12' as bigint), cast(1.9 as integer);`

PostgreSQL:
```
 text | int8 | int4 
------+------+------
 1    |   12 |    2
(1 row)
```
pgrs:
```
 text | ?column? | int4 
------+----------+------
 1    |       12 |    2
(1 row)
```

### DDL (`06_ddl.sql`)

**#49** `select col from "Mixed";`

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
```

**#50** `create table t8 (a int default (1 + 2), b text default 'x' || 'y');`

PostgreSQL:
```
CREATE TABLE
```
pgrs:
```
ERROR:  syntax error at or near "||"
```

**#51** `insert into t8 default values;`

PostgreSQL:
```
INSERT 0 1
```
pgrs:
```
ERROR:  relation "t8" does not exist
```

**#52** `select * from t8;`

PostgreSQL:
```
 a | b  
---+----
 3 | xy
(1 row)
```
pgrs:
```
ERROR:  relation "t8" does not exist
```

### INSERT/UPDATE/DELETE (`07_dml.sql`)

**#15** `select id, v, n from t order by id;`

PostgreSQL:
```
 id |  v   | n  
----+------+----
  1 | none |  1
  2 | none | 20
  3 | x    | 30
  4 | none |   
  5 | y    | 50
  6 | none | 20
  7 | 12   |   
(7 rows)
```
pgrs:
```
 id |  v   | n  
----+------+----
  1 | none |  1
  2 | none | 20
  3 | x    | 30
  4 | none |   
  5 | y    | 50
  7 | none | 20
  8 | 12   |   
(7 rows)
```

**#16** `update t set n = n + 1 returning id, n;`

PostgreSQL:
```
 id | n  
----+----
  1 |  2
  4 |   
  7 |   
  2 | 21
  3 | 31
  5 | 51
  6 | 21
(7 rows)

UPDATE 7
```
pgrs:
```
 id | n  
----+----
  1 |  2
  4 |   
  8 |   
  2 | 21
  3 | 31
  5 | 51
  7 | 21
(7 rows)

UPDATE 7
```

**#21** `select id, n from t order by id;`

PostgreSQL:
```
 id | n  
----+----
  1 |   
  2 | 21
  3 | 31
  4 |   
  5 | 51
  6 | 21
  7 |   
(7 rows)
```
pgrs:
```
 id | n  
----+----
  1 |   
  2 | 21
  3 | 31
  4 |   
  5 | 51
  7 | 21
  8 |   
(7 rows)
```

**#22** `delete from t where n is null returning id;`

PostgreSQL:
```
 id 
----
  4
  7
  1
(3 rows)

DELETE 3
```
pgrs:
```
 id 
----
  4
  8
  1
(3 rows)

DELETE 3
```

**#31** `select currval('t_id_seq');`

PostgreSQL:
```
 currval 
---------
      11
(1 row)
```
pgrs:
```
 currval 
---------
      12
(1 row)
```

**#32** `select nextval('t_id_seq');`

PostgreSQL:
```
 nextval 
---------
      12
(1 row)
```
pgrs:
```
 nextval 
---------
      13
(1 row)
```

### 制約とエラー (`08_constraints_errors.sql`)

**#4** `insert into c values (3, 'c@x', null);`

PostgreSQL:
```
ERROR:  null value in column "age" of relation "c" violates not-null constraint
DETAIL:  Failing row contains (3, c@x, null).
```
pgrs:
```
ERROR:  null value in column "age" of relation "c" violates not-null constraint
```

**#5** `insert into c (id, email) values (3, 'c@x');`

PostgreSQL:
```
ERROR:  null value in column "age" of relation "c" violates not-null constraint
DETAIL:  Failing row contains (3, c@x, null).
```
pgrs:
```
ERROR:  null value in column "age" of relation "c" violates not-null constraint
```

**#8** `insert into c values (null, 'z', 1);`

PostgreSQL:
```
ERROR:  null value in column "id" of relation "c" violates not-null constraint
DETAIL:  Failing row contains (null, z, 1).
```
pgrs:
```
ERROR:  null value in column "id" of relation "c" violates not-null constraint
```

**#10** `update c set age = null where id = 1;`

PostgreSQL:
```
ERROR:  null value in column "age" of relation "c" violates not-null constraint
DETAIL:  Failing row contains (1, a@x, null).
```
pgrs:
```
ERROR:  null value in column "age" of relation "c" violates not-null constraint
```

**#21** `select sum('a');`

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
```

**#29** `select * from c where count(*) > 1;`

PostgreSQL:
```
ERROR:  aggregate functions are not allowed in WHERE
LINE 1: select * from c where count(*) > 1;
                              ^
```
pgrs:
```
ERROR:  aggregate functions are not allowed in this context
```

**#37** `select 1 union select 'a';`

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

**#40** `select 1 +;`

PostgreSQL:
```
ERROR:  syntax error at or near ";"
LINE 1: select 1 +;
                  ^
```
pgrs:
```
ERROR:  syntax error at end of input
```

**#41** `select from c where;`

PostgreSQL:
```
ERROR:  syntax error at or near ";"
LINE 1: select from c where;
                           ^
```
pgrs:
```
ERROR:  syntax error at end of input
```

**#42** `select * from c where id = 1 and;`

PostgreSQL:
```
ERROR:  syntax error at or near ";"
LINE 1: select * from c where id = 1 and;
                                        ^
```
pgrs:
```
ERROR:  syntax error at end of input
```

**#43** `select count(*) from;`

PostgreSQL:
```
ERROR:  syntax error at or near ";"
LINE 1: select count(*) from;
                            ^
```
pgrs:
```
ERROR:  syntax error at end of input
```

### SELECTの基本(WHERE/ORDER BY/LIMIT/DISTINCT) (`09_select.sql`)

**#28** `select emp.name from emp e;`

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
```

### 集約とGROUP BY (`10_aggregates.sql`)

**#21** `select dept, sum(salary) filter (where id > 1) from emp group by dept;`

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
ERROR:  FILTER clause is not supported yet
```

### 結合 (`11_joins.sql`)

**#29** `select * from emp join dept;`

PostgreSQL:
```
ERROR:  syntax error at or near ";"
LINE 1: select * from emp join dept;
                                   ^
```
pgrs:
```
ERROR:  syntax error at end of input
```

### サブクエリとCTE (`12_subqueries.sql`)

**#12** `select salary > all (select salary from emp where dept = 'sales') from emp where id = 2;`

PostgreSQL:
```
 ?column? 
----------
 t
(1 row)
```
pgrs:
```
 __all__> 
----------
 t
(1 row)
```

**#13** `select 85 = any (select salary from emp), 1 = any (select salary from emp);`

PostgreSQL:
```
 ?column? | ?column? 
----------+----------
 t        | f
(1 row)
```
pgrs:
```
 __any__= | __any__= 
----------+----------
 t        | f
(1 row)
```

**#14** `select 1 < all (select boss from emp);`

PostgreSQL:
```
 ?column? 
----------
 f
(1 row)
```
pgrs:
```
 __all__< 
----------
 f
(1 row)
```

**#24** `with recursive r(n) as (select 1 union all select n + 1 from r where n < 3) select * from r;`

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

**#29** `select * from (select 1);`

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

**#8** `select 1 as a union select 2 order by a + 1;`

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

**#10** `select null union select 1 order by 1;`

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

**#12** `select 1 union select 'x';`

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

**#16** `select x from (values (1), (null), (null)) v(x) union select null order by 1;`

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

**#28** `start transaction;`

PostgreSQL:
```
START TRANSACTION
```
pgrs:
```
BEGIN
```

### 設定・EXPLAIN・その他 (`15_misc.sql`)

**#6** `show datestyle;`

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

**#7** `select current_user, current_schema();`

PostgreSQL:
```
 current_user | current_schema 
--------------+----------------
 postgres     | public
(1 row)
```
pgrs:
```
ERROR:  syntax error at or near "("
```

**#14** `select length(gen_random_uuid());`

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

**#0** `select now() is not null;`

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
HINT:  No function matches the given name and argument types. You might need to add explicit type casts.
```

**#1** `select date '2024-01-15' + 1;`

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
```

**#2** `select '2024-01-15'::date;`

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

**#3** `select interval '1 day';`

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
```

**#4** `select extract(year from date '2024-03-01');`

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
```

**#5** `select row_number() over () from (values (1), (2)) v(x);`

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
```

**#6** `select x, sum(x) over (order by x) from (values (1), (2), (3)) v(x);`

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
```

**#7** `select array[1, 2, 3];`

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
```

**#8** `select '{"a": 1}'::json;`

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

**#9** `select '{"a": 1}'::jsonb -> 'a';`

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

**#10** `select '\x41'::bytea;`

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

**#11** `select 'abc' ~ 'b';`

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
```

**#12** `select regexp_replace('abc', 'b', 'x');`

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
HINT:  No function matches the given name and argument types. You might need to add explicit type casts.
```

**#13** `select generate_series(1, 3);`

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
HINT:  No function matches the given name and argument types. You might need to add explicit type casts.
```

**#14** `select * from generate_series(1, 3);`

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
```

**#15** `select x from (values (1), (2)) v(x) where x = any (array[1]);`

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
```

**#16** `select count(*) from pg_catalog.pg_class where relname = 'nothing';`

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
```

**#17** `select table_name from information_schema.tables where table_schema = 'nothing';`

PostgreSQL:
```
 table_name 
------------
(0 rows)
```
pgrs:
```
ERROR:  relation "tables" does not exist
```

**#18** `select format('%s-%s', 'a', 'b');`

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
HINT:  No function matches the given name and argument types. You might need to add explicit type casts.
```

**#19** `select to_char(1234.5, '9999.99');`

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
HINT:  No function matches the given name and argument types. You might need to add explicit type casts.
```

**#20** `select 'a'::text collate "C";`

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
```

**#21** `select 1 from (values (1)) v(x), lateral (select x) s;`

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
```

**#23** `update up set a = 1 from (select 1) s;`

PostgreSQL:
```
UPDATE 0
```
pgrs:
```
ERROR:  syntax error at or near "from"
```

**#24** `savepoint s1;`

PostgreSQL:
```
ERROR:  SAVEPOINT can only be used in transaction blocks
```
pgrs:
```
ERROR:  syntax error at or near "savepoint"
```

**#26** `select row(1, 2);`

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
HINT:  No function matches the given name and argument types. You might need to add explicit type casts.
```

**#27** `select (1, 2) = (1, 2);`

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
```
