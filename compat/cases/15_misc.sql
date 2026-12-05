-- 設定・EXPLAIN・その他
show server_encoding;
show transaction isolation level;
set application_name = 'myapp';
show application_name;
show nope;
set datestyle to 'ISO, MDY';
show datestyle;
select current_user, current_schema();
select current_schema;
select 1 as "Quoted Name", 2 as "select";
select 1 -- comment
;
select /* block /* nested */ comment */ 2;
select 1; select 2;
;
select length(gen_random_uuid());
