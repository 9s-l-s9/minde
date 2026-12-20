;;; SPDX-License-Identifier: GPL-3.0-or-later
;;; A pointing event fixes identity before a transcript can arrive.

(define-module (minde pointing)
  #:use-module (ice-9 match)
  #:use-module (srfi srfi-1)
  #:use-module (srfi srfi-13)
  #:use-module (srfi srfi-14)
  #:use-module (minde compositor proposal)
  #:export (point-row pointed-proposal reverse-proposal))

(define (lookup snapshot id)
  (find (lambda (w) (eqv? (assq-ref w 'id) id))
        (vector->list (assq-ref snapshot 'windows))))

(define (point-row snapshot rows sample size)
  ;; A small box near the sample works even when another window obscures
  ;; the centre. wm-show-hints checks the hit at its corners and centre.
  (match (list (manual-head) sample)
    (((head x y w h) (id px py))
     (let ((window (lookup snapshot id)))
       (and window (not (assv id rows)) (< (length rows) 2)
            (<= x px (+ x w -1)) (<= y py (+ y h -1))
            (assq-ref window 'visible)
            (equal? (assq-ref window 'group) (assq-ref snapshot 'focused-group))
            (or (assq-ref window 'floating)
                (any (lambda (f) (and (eqv? (assq-ref f 'head) head)
                                      (assq-ref f 'selected)))
                     (vector->list (assq-ref window 'locations))))
            (match (assq-ref window 'geometry)
              (#(wx wy ww wh)
               (and (>= ww size) (>= wh size)
                    (<= wx px (+ wx ww -1)) (<= wy py (+ wy wh -1))
                    (list id (max wx (min (- px (quotient size 2)) (- (+ wx ww) size)))
                          (max wy (min (- py (quotient size 2)) (- (+ wy wh) size)))
                          size size
                          (format #f "~a   #~a ~a" (1+ (length rows)) id
                                  (caption (assq-ref window 'title))))))
              (_ #f)))))
    (_ #f)))

(define (words text)
  (and (<= (string-length text) 256)
       (string-join
        (string-tokenize (string-downcase text)
                         (char-set-delete char-set:graphic #\. #\, #\! #\?)))))

(define (browser? window)
  (let ((app (and window (assq-ref window 'app-id))))
    (and (string? app)
         (member (string-downcase app)
                 '("firefox" "firefox-esr" "org.mozilla.firefox" "chromium"
                   "chromium-browser" "google-chrome" "org.chromium.chromium")))))

(define (pointed-proposal snapshot rows text)
  ;; Application identity only disambiguates the requested share between
  ;; two already selected IDs. Ignore titles and current pointer or focus.
  (match (map car rows)
    ((first second)
     (let ((share
            (match (words text)
              ((or "das hier neben das da" "gleich breit" "=") 1/2)
              ((or "zwei drittel für das erste" "1") 2/3)
              ((or "zwei drittel für das zweite" "2") 1/3)
              ((or "das hier neben das da zwei drittel für den browser"
                   "zwei drittel für den browser")
               (let ((a (browser? (lookup snapshot first)))
                     (b (browser? (lookup snapshot second))))
                 (cond ((and a (not b)) 2/3) ((and b (not a)) 1/3) (else #f))))
              (_ #f))))
       (and share (pair-proposal first second share))))
    (_ #f)))

(define (reverse-proposal draft text)
  (and (member (words text) '("andersrum" "andersherum" "swap"))
       (pair-proposal (assq-ref draft 'right) (assq-ref draft 'left)
                      (- 1 (cadr (assq-ref draft 'spec))))))
