-- 集合演算
select 1 union select 1 union all select 2 order by 1;
select 1 union all select 1;
select 2 union select 1 order by 1;
select x from (values (1), (2), (2), (3)) v(x) intersect select x from (values (2), (2), (4)) w(x);
select x from (values (1), (2), (2), (3)) v(x) intersect all select x from (values (2), (2), (4)) w(x);
select x from (values (1), (2), (2), (3)) v(x) except select x from (values (2)) w(x) order by 1;
select x from (values (1), (2), (2), (3)) v(x) except all select x from (values (2)) w(x) order by 1;
select 1 as a union select 2.5 order by a desc;
select 1 as a union select 2 order by a + 1;
select 'a' union select 'b' order by 1;
select null union select 1 order by 1;
select 1 union select 1, 2;
select 1 union select 'x';
select 1, 'a' union all select 2, 'b' order by 2 desc;
(select 1) union (select 2) order by 1 limit 1;
select 1 union select 2 intersect select 2 order by 1;
select x from (values (1), (null), (null)) v(x) union select null order by 1;
