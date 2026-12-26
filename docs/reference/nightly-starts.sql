-- Session starts during the last finished nightly run (#1289): how many overlapped it, how many
-- were late and the slowest duration_ms. No row before a first run or after one that did not
-- finish. For another window, a dry run's or a baseline's, replace the SELECT inside `night` with
-- VALUES ('<from>', '<to>'), two RFC 3339 times.
-- Approximate: a start's span is duration_ms before read_at, the time its block was built, and a
-- start that left no row is not counted.
WITH night(from_at, to_at) AS (
    SELECT json_extract(value, '$.run'), json_extract(value, '$.ended_at')
      FROM config
     WHERE key = 'nightly_last_run'
       AND json_extract(value, '$.ended_at') IS NOT NULL
)
SELECT night.from_at,
       night.to_at,
       COUNT(r.event_id) AS starts,
       COUNT(r.event_id) FILTER (WHERE r.status LIKE '%context timed out%'
                                    OR r.status LIKE '%context lexical fallback%') AS late,
       MAX(r.duration_ms) AS worst_ms
  FROM night
  LEFT JOIN recall_injections AS r
    ON julianday(r.read_at) >= julianday(night.from_at)
   AND julianday(r.read_at) - r.duration_ms / 86400000.0 <= julianday(night.to_at)
 GROUP BY night.from_at, night.to_at;
