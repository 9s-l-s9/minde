#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# No-op baseline adapter: performs zero actions to verify that task verifiers
# reject untouched initial states.
set -eu

metrics_out=$1
jq -cn '{
  agent: "noop",
  model: "none",
  exit_code: 0,
  timed_out: false,
  turns: 0,
  tool_calls: 0,
  script_fallbacks: 0,
  input_tokens: null,
  output_tokens: null,
  cache_read_tokens: null,
  cost_usd: 0
}' >"$metrics_out"
