#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Verifier for 05-browser-multistep-form.
set -eu

out=$1
sub="$RUN_TASK_STATE/submission.json"

if [ ! -s "$sub" ]; then
    jq -cn '{reward:0, detail:"no submission received by local fixture server"}' >"$out"
    exit 0
fi

check=$(jq -r '
  if .name != "Ada Example" then "wrong name: \(.name)"
  elif .email != "ada@example.test" then "wrong email: \(.email)"
  elif .role != "Systems Engineer" then "wrong role: \(.role)"
  elif .linux_years != 6 then "wrong linux_years: \(.linux_years)"
  elif .terms != true then "terms not checked"
  elif .filename != "synthetic-cv.txt" then "wrong filename: \(.filename)"
  elif ((.cv_text // "") | contains("Ada Example")) | not then "missing CV contents"
  elif .cover_note != "Interested in Wayland compositors and reliable automation." then "wrong cover_note"
  elif .confirmed != true then "submission not confirmed"
  else "ok" end
' "$sub" 2>/dev/null || printf 'invalid JSON submission')

if [ "$check" = ok ]; then
    jq -cn '{reward:1, detail:"multi-step form submitted with all verified fields"}' >"$out"
else
    jq -cn --arg detail "$check" '{reward:0, detail:$detail}' >"$out"
fi
