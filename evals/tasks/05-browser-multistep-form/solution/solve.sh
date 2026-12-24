#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Oracle reference solution for 05-browser-multistep-form (requires --browser-debug 1).
set -eu

win_id=$(mindectl query windows --json | jq -r '.windows[0].id')
mindectl call focus-window! "((window . $win_id))" --wait --json >/dev/null

# Uses mindectl browser eval when remote debugging is enabled.
note=$(cat "$PWD/note.txt")
cv=$(cat "$PWD/synthetic-cv.txt")

mindectl browser eval "$win_id" --expression "(() => {
  document.getElementById('full-name').value = 'Ada Example';
  document.getElementById('email').value = 'ada@example.test';
  const role = document.getElementById('role');
  role.value = 'Systems Engineer';
  role.dispatchEvent(new Event('change', { bubbles: true }));
  document.getElementById('linux-years').value = '6';
  document.getElementById('terms').checked = true;
  document.getElementById('next-btn').click();
  const dt = new DataTransfer();
  dt.items.add(new File([$(printf '%s' "$cv" | jq -Rs .)], 'synthetic-cv.txt', { type: 'text/plain' }));
  const inp = document.getElementById('cv-file');
  inp.files = dt.files;
  inp.dispatchEvent(new Event('change', { bubbles: true }));
  document.getElementById('cover-note').value = $(printf '%s' "$note" | jq -Rs .);
  return 'step1-ok';
})()" >/dev/null

sleep 0.4
mindectl browser click "$win_id" --selector '#review-btn' >/dev/null
sleep 0.2
mindectl browser click "$win_id" --selector '#confirm-submit-btn' >/dev/null
sleep 0.5
