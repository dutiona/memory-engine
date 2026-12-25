-- Model-initiated recalls against main-agent prompts, per session: the switch-on rule's second
-- test (at least one model-initiated recall per ten prompts). A recall counts when a captured
-- tool result names its call ID and the call record names the same machine. A read by id
-- (`recall(id)`, whose record has `read`) is not a search and is not counted.
-- Cohort: live sessions only, prompts delivered through POST /lifecycle/events (source
-- 'lifecycle'); imported history (source 'backfill' or a plugin store's kind) is never counted.
-- Window: every live session the store holds; the query takes no window.
SELECT p.machine,
       p.session_id,
       p.prompts,
       COALESCE(r.recalls, 0) AS recalls
  FROM (SELECT json_extract(payload, '$.machine') AS machine,
               session_id,
               COUNT(*) AS prompts
          FROM events
         WHERE json_valid(payload)
           AND json_extract(payload, '$.kind') = 'prompt'
           AND json_extract(payload, '$.actor') = 'main'
           AND source = 'lifecycle'
         GROUP BY 1, 2) AS p
  LEFT JOIN (SELECT r.machine,
                    e.session_id,
                    COUNT(DISTINCT r.call_event) AS recalls
               FROM lifecycle_receipts AS r
               JOIN events AS e ON e.id = r.event_row
               JOIN events AS c ON c.id = r.call_event
              WHERE json_valid(c.payload)
                AND json_extract(c.payload, '$.tool') = 'recall'
                AND json_type(c.payload, '$.read') IS NULL
              GROUP BY r.machine, e.session_id) AS r
    ON r.machine = p.machine AND r.session_id = p.session_id
 ORDER BY p.machine, p.session_id;
