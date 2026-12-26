-- Session starts that got an answer, per machine, over the last seven days (#1248). One row for
-- each machine, then the sums as '(total)', which is there even when no machine is.
--   answered     the server had its answer ready in time, with memories or with "nothing relevant"
--   timed_out    the server's time ran out, or nobody waited for the answer any more
--   no_row       the event arrived and no context read was logged for it
--   last_failed  the newest starts that failed in a row, 0 when the newest was answered
-- A start is a live session_start event (source 'lifecycle'), by the client's clock. The last hour
-- is left out: a start's event can still wait in its client's outbox.
-- Starts are in the order of the client: time, sequence, event ID (ADR-0020 section 5).
WITH starts(machine, at, seq, event_id, class) AS (
    SELECT json_extract(e.payload, '$.machine'),
           e.timestamp,
           json_extract(e.payload, '$.seq'),
           json_extract(e.payload, '$.event_id'),
           CASE WHEN r.event_id IS NULL THEN 'no row'
                WHEN r.status LIKE '%context timed out%' THEN 'timed out'
                ELSE 'answered' END
      FROM events AS e
      LEFT JOIN recall_injections AS r
        ON r.machine = json_extract(e.payload, '$.machine')
       AND r.event_id = json_extract(e.payload, '$.event_id')
     WHERE e.timestamp >= strftime('%Y-%m-%dT%H:%M:%S', 'now', '-7 days')
       AND e.timestamp < strftime('%Y-%m-%dT%H:%M:%S', 'now', '-1 hour')
       AND json_valid(e.payload)
       AND json_extract(e.payload, '$.kind') = 'session_start'
       AND e.source = 'lifecycle'
),
-- answered_since: how many starts were answered from this one to the newest.
ranked AS (
    SELECT machine,
           class,
           SUM(class = 'answered')
               OVER (PARTITION BY machine ORDER BY at DESC, seq DESC, event_id DESC) AS answered_since
      FROM starts
),
machines AS (
    SELECT machine,
           COUNT(*) AS starts,
           SUM(class = 'answered') AS answered,
           SUM(class = 'timed out') AS timed_out,
           SUM(class = 'no row') AS no_row,
           SUM(answered_since = 0) AS last_failed
      FROM ranked
     GROUP BY machine
     ORDER BY machine
)
SELECT machine, starts, answered, timed_out, no_row, last_failed FROM machines
UNION ALL
SELECT '(total)',
       COALESCE(SUM(starts), 0),
       COALESCE(SUM(answered), 0),
       COALESCE(SUM(timed_out), 0),
       COALESCE(SUM(no_row), 0),
       COALESCE(SUM(last_failed), 0)
  FROM machines;
