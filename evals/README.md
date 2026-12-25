# Minde Agent Evaluation Harness (`evals/`)

An isolated, reproducible benchmark matrix for measuring and improving Minde as
an Agent-Computer Interface (ACI) across models and Minde revisions (Issue #195).

## Core Rules

1. **Optimize Minde, not the eval harness or task prompts.** Keep the reference
   harness (`pi`) and each task's `instruction.md` frozen across baseline and
   follow-up runs. Only change a task prompt if the prompt itself is broken or
   ambiguous by mistake.
2. **Strictly synthetic, offline and privacy-safe.** No personal data, no
   private URLs, no live desktop side effects and no committed run outputs.
   Outputs default to `build/evals/<run-id>/` (gitignored).
3. **Minde stack only.** Orchestration and fixtures use POSIX shell, Guile
   Scheme and DuckDB SQL, matching `CONTRIBUTING.md`.
4. **Batched app dependencies.** Core tasks run inside `manifest.scm`; browser
   and complex GUI tasks run as separate opt-in batches.

## Harbor-Inspired Task Layout

Each directory under `evals/tasks/<task-id>/` contains:

```text
evals/tasks/<task-id>/
├── task.json          # id, batch, category, split (public|holdout), timeout_sec, requires
├── instruction.md     # frozen outcome-focused prompt given to the agent
├── setup.sh           # prepares the isolated nested desktop and local fixtures
├── tests/verify.sh    # deterministic verifier; writes reward (0 or 1) and details
└── solution/solve.sh  # oracle reference solution proving the task is solvable
```

## Quick Start

Enter Minde's development shell (which supplies `Xvfb`, `foot`, `guile`, `jq`,
`imagemagick`, `wl-clipboard`, etc.):

```sh
guix shell -m manifest.scm
```

Validate the harness and verifiers deterministically first (must get 0% on
`noop` and 100% on `oracle`):

```sh
evals/run --agent noop --batch core
evals/run --agent oracle --batch core
```

Run a real baseline with the fixed `pi` reference harness (CLI transport),
the `pi-mcp` transport arm (`mindectl mcp` with inline PNG screenshots), or
`agy` for Gemini models:

```sh
evals/run --agent pi --model openai-codex/gpt-6.1-terra --batch core
evals/run --agent pi --model openai-codex/gpt-6.3-astra --batch core
evals/run --agent pi --model anthropic/claude-opus-5-6 --batch core
evals/run --agent pi-mcp --model anthropic/claude-haiku-5-5 --batch browser
evals/run --agent pi --model openai-codex/gpt-5.6-sol --batch core
evals/run --agent agy --model gemini-helium-high --batch core
evals/run --agent agy --model gemini-4-neon-high --batch core
```

To test alternative skill drafts in a separate experimental arm without altering
the frozen `evals/skill/SKILL.md` baseline, pass `--skill-dir DIR --skill-arm NAME`.

Run the offline browser multi-step form benchmark in both coordinate-only and
Chromium-debugging modes (requires `chromium` on `PATH`):

```sh
evals/run --agent pi --model anthropic/claude-haiku-5-5 --batch browser --browser-debug 0
evals/run --agent pi --model anthropic/claude-haiku-5-5 --batch browser --browser-debug 1
```

Run the optional complex GUI batch (requires `inkscape` on `PATH`):

```sh
evals/run --agent pi --model anthropic/claude-haiku-5-5 --batch gui
```

## Reporting with DuckDB

Every run writes `results.jsonl` plus per-task `trace.jsonl` files inside the
output directory (default `build/evals/<run-id>/`). Summarize one or more run
directories with DuckDB:

```sh
MINDE_EVAL_GLOB='build/evals/*/results.jsonl' \
  guix shell duckdb -- duckdb < evals/report.sql
```

Or generate a self-contained offline HTML notebook with interactive SVG plots:

```sh
evals/report-html build/evals/report.html
```
