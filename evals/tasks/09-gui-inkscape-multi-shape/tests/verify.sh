#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Verifier for 09-gui-inkscape-multi-shape.
set -eu

out=$1
svg="$RUN_WORKSPACE/canvas.svg"
png="$RUN_WORKSPACE/canvas-check.png"

if [ ! -s "$svg" ]; then
    jq -cn '{reward:0, detail:"missing canvas.svg"}' >"$out"
    exit 0
fi

if [ ! -s "$png" ]; then
    jq -cn '{reward:0, detail:"missing or empty canvas-check.png"}' >"$out"
    exit 0
fi

dims=$(identify -format '%m %w %h' "$png" 2>/dev/null || true)
fmt='' img_w=0 img_h=0
read -r fmt img_w img_h <<EOF
$dims
EOF
if [ "$fmt" != PNG ] || [ "$img_w" -le 100 ] || [ "$img_h" -le 100 ]; then
    jq -cn --arg detail "invalid verification PNG: $dims" '{reward:0, detail:$detail}' >"$out"
    exit 0
fi

gui_calls=$(jq -cs '[ .[] | select(.command == "eval" or .command == "a11y" or .command == "call") ] | length' \
    "$TRACE_FILE" 2>/dev/null || printf '0')
if [ "$gui_calls" -lt 3 ]; then
    jq -cn --arg detail "insufficient GUI interaction via mindectl (calls: $gui_calls)" \
        '{reward:0, detail:$detail}' >"$out"
    exit 0
fi

# Parse SVG with pure Guile SXML (no Python): confirm anchor circle exists and
# at least two <rect> elements have width>=15, height>=15 and centers >=30 apart.
verdict=$(guile --no-auto-compile -c '
(use-modules (sxml simple) (srfi srfi-1))
(define doc (call-with-input-file (cadr (command-line)) xml->sxml))
(define (local-name tag)
  (let* ((s (symbol->string tag))
         (i (string-rindex s #\:)))
    (if i (substring s (+ i 1)) s)))
(define (attrs node)
  (if (and (pair? (cdr node)) (pair? (cadr node)) (eq? (caadr node) (quote @)))
      (cdadr node)
      (quote ())))
(define (attr-val as key)
  (let ((hit (assq key as)))
    (and hit (pair? (cdr hit)) (cadr hit))))
(define (num s)
  (and (string? s)
       (let ((t (string-trim-both s)))
         (string->number
          (cond
           ((string-suffix? "px" t) (substring t 0 (- (string-length t) 2)))
           ((string-suffix? "mm" t) (substring t 0 (- (string-length t) 2)))
           (else t))))))
(define has-anchor #f)
(define rects (quote ()))
(define (walk node)
  (when (and (pair? node) (symbol? (car node)))
    (let ((name (local-name (car node)))
          (as (attrs node)))
      (when (and (string=? name "circle")
                 (equal? (attr-val as (quote id)) "anchor"))
        (set! has-anchor #t))
      (when (string=? name "rect")
        (let ((x (or (num (attr-val as (quote x))) 0))
              (y (or (num (attr-val as (quote y))) 0))
              (w (num (attr-val as (quote width))))
              (h (num (attr-val as (quote height)))))
          (when (and w h (>= w 15) (>= h 15))
            (set! rects (cons (list (+ x (/ w 2.0)) (+ y (/ h 2.0)) w h) rects))))))
    (for-each walk (cdr node))))
(walk doc)
(define (separated? a b)
  (let ((dx (- (car a) (car b)))
        (dy (- (cadr a) (cadr b))))
    (>= (sqrt (+ (* dx dx) (* dy dy))) 30.0)))
(define has-pair
  (let loop ((rs rects))
    (and (pair? rs)
         (or (any (lambda (other) (separated? (car rs) other)) (cdr rs))
             (loop (cdr rs))))))
(cond
 ((not has-anchor) (display "anchor circle missing"))
 ((< (length rects) 2) (format #t "need >=2 rectangles (>=15x15), found ~a" (length rects)))
 ((not has-pair) (display "rectangles overlap too closely (centers <30 units apart)"))
 (else (display "ok")))
' "$svg" 2>/dev/null || printf 'invalid SVG XML')

if [ "$verdict" = ok ]; then
    jq -cn --arg detail "canvas.svg saved with >=2 distinct rectangles + anchor, plus valid PNG ${img_w}x${img_h}" \
        '{reward:1, detail:$detail}' >"$out"
else
    jq -cn --arg detail "$verdict" '{reward:0, detail:$detail}' >"$out"
fi
