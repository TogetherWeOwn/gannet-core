WITH columns AS (
  SELECT
    (SELECT group_concat(name, ',') FROM (SELECT name FROM pragma_table_info('member') ORDER BY cid)) AS members,
    (SELECT group_concat(name, ',') FROM (SELECT name FROM pragma_table_info('spend') ORDER BY cid)) AS spends
)
SELECT CASE
  WHEN members = 'user,role,active,generation,cap'
   AND spends = 'request,user,key,period,fingerprint,exposure,state,seq' THEN 'legacy'
  WHEN members = 'user,role,active,generation,cap,jobs,burst'
   AND spends = 'request,user,key,period,fingerprint,exposure,state,seq,ended' THEN 'guarded'
  ELSE 'incompatible'
END AS layout FROM columns
