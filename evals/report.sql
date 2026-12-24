-- Summarize Minde agent benchmark runs (Issue #195).
-- Usage:
--   MINDE_EVAL_GLOB='build/evals/*/results.jsonl' \
--     guix shell duckdb -- duckdb < evals/report.sql
.mode markdown

CREATE TEMP VIEW runs AS
SELECT *
FROM read_ndjson(
  coalesce(nullif(getenv('MINDE_EVAL_GLOB'), ''), 'build/evals/*/results.jsonl'),
  auto_detect = true,
  union_by_name = true
);

.print Leaderboard by commit, agent, model and batch
SELECT
  minde_commit AS commit,
  agent,
  model,
  batch,
  browser_debug,
  count(*) FILTER (WHERE status != 'skip') AS runs,
  sum(CASE WHEN status = 'pass' THEN 1 ELSE 0 END) AS passed,
  round(100.0 * sum(CASE WHEN status = 'pass' THEN 1 ELSE 0 END)
        / nullif(count(*) FILTER (WHERE status != 'skip'), 0), 1) AS pass_pct,
  round(quantile_cont(duration_ms, 0.5) FILTER (WHERE status != 'skip') / 1000.0, 1) AS median_s,
  round(avg(turns) FILTER (WHERE status != 'skip'), 1) AS avg_turns,
  round(avg(mindectl_calls) FILTER (WHERE status != 'skip'), 1) AS avg_calls,
  sum(coalesce(refused, 0) + coalesce(errors, 0)) AS friction,
  sum(coalesce(coord_clicks, 0)) AS coord_clicks,
  sum(coalesce(script_fallbacks, 0)) AS script_fallbacks,
  round(sum(coalesce(cost_usd, 0)), 4) AS cost_usd
FROM runs
GROUP BY ALL
ORDER BY pass_pct DESC NULLS LAST, median_s ASC NULLS LAST;

.print
.print Per-task matrix
SELECT
  task_id,
  split,
  category,
  agent,
  model,
  browser_debug,
  status,
  round(duration_ms / 1000.0, 1) AS sec,
  turns,
  mindectl_calls AS calls,
  coalesce(refused, 0) + coalesce(errors, 0) AS friction,
  coord_clicks,
  script_fallbacks,
  detail
FROM runs
ORDER BY task_id, agent, model, attempt;
