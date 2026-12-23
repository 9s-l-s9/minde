-- How agents use mindectl. Reads the trace described in doc/diagnostics.md:
--   guix shell duckdb -- duckdb < scripts/trace-report.sql
.mode markdown

CREATE TEMP VIEW calls AS
SELECT *, make_timestamp(ts_ms * 1000) AS moment,
  -- the harness is the first caller that is not a shell or a helper
  coalesce(list_filter(callers, lambda c: NOT regexp_matches(c,
    '^(\.?(ba|da|fi|z)?sh(-real)?|timeout|env|xargs|time|sudo|make|bwrap|mindectl.*|minde-(a11y|browser)):'))[1], 'unknown') AS caller,
  split_part(caller, ':', 1) AS harness
FROM read_ndjson(coalesce(nullif(getenv('XDG_STATE_HOME'), ''), getenv('HOME') || '/.local/state')
                 || '/minde/trace.jsonl',
  columns = {ts_ms: 'BIGINT', callers: 'VARCHAR[]', command: 'VARCHAR', arguments: 'VARCHAR',
             ms: 'BIGINT', result: 'VARCHAR', code: 'INTEGER', error: 'VARCHAR'},
  ignore_errors = true);

CREATE TEMP VIEW functions AS
SELECT *, unnest(list_distinct(CASE command
    WHEN 'eval' THEN regexp_extract_all(arguments, '\((wm-[^\s()]+|[a-z][^\s()]*(?:window|frame|group|action|api|desktop)[^\s()]*)', 1)
    WHEN 'call' THEN ['call ' || split_part(arguments, ' ', 1)]
    WHEN 'a11y' THEN ['a11y ' || split_part(arguments, ' ', 1)]
    WHEN 'browser' THEN ['browser ' || split_part(arguments, ' ', 1)]
    ELSE [command] END)) AS function
FROM calls;

CREATE TEMP VIEW clicks AS
SELECT *, moment - lag(moment) OVER w AS gap, abs(x - lag(x) OVER w) + abs(y - lag(y) OVER w) AS distance
FROM (SELECT *, try_cast(regexp_extract(arguments, 'wm-warp-pointer (-?\d+)', 1) AS INTEGER) AS x,
             try_cast(regexp_extract(arguments, 'wm-warp-pointer -?\d+ (-?\d+)', 1) AS INTEGER) AS y FROM calls)
WHERE x IS NOT NULL
WINDOW w AS (PARTITION BY caller ORDER BY ts_ms);

.print Per harness
SELECT harness, count(*) AS calls, count(DISTINCT caller) AS sessions,
  sum((result = 'refused')::INT) AS refused, sum((result = 'error')::INT) AS errors,
  quantile_cont(ms, 0.95)::INT AS p95_ms, max(moment)::DATE AS last
FROM calls GROUP BY harness ORDER BY calls DESC;

.print
.print Functions
SELECT function, count(*) AS calls, sum((result = 'refused')::INT) AS refused,
  sum((result = 'error')::INT) AS errors
FROM functions GROUP BY function ORDER BY calls DESC LIMIT 40;

.print
.print Errors
SELECT command, error, count(*) AS times, max(moment)::DATE AS last
FROM calls WHERE result = 'error' GROUP BY ALL ORDER BY times DESC LIMIT 20;

.print
.print Clicks by coordinate, and those soon corrected nearby (probably missed)
SELECT harness, count(*) AS clicks,
  count(*) FILTER (gap < INTERVAL 30 SECOND AND distance BETWEEN 1 AND 80) AS corrected
FROM clicks GROUP BY harness ORDER BY clicks DESC;

.print
.print Same call again within ten seconds
SELECT harness, command, left(arguments, 80) AS arguments, count(*) AS times
FROM (SELECT *, moment - lag(moment) OVER (PARTITION BY caller, command, arguments ORDER BY ts_ms) AS gap FROM calls)
WHERE gap < INTERVAL 10 SECOND GROUP BY ALL ORDER BY times DESC LIMIT 15;
