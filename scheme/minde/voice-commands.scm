;;; SPDX-License-Identifier: GPL-3.0-or-later
;;; A deliberately small vocabulary for final transcripts on the command
;;; channel. Only the local client sees the text.

(define-module (minde voice-commands)
  #:use-module (ice-9 match)
  #:use-module (srfi srfi-13)
  #:export (transcript-intent voice-action utterance-id?))

(define (transcript-intent text)
  (and (string? text) (<= 1 (string-length text) 128)
       (let* ((line (string-downcase (string-normalize-nfc (string-trim-both text))))
              (words (if (or (string-suffix? "." line) (string-suffix? "!" line))
                         (string-drop-right line 1) line)))
         (match words
           ((or "nächstes fenster" "naechstes fenster") 'next)
           ("etwas breiter" 'wider)
           ((or "noch mehr" "noch einmal") 'repeat)
           ((or "zurück" "zurueck") 'back)
           ((or "editor fokussieren" "focus editor") 'editor)
           (_ #f)))))

(define (voice-action intent)
  (case intent
    ((next editor) 'focus-window!)
    ((wider repeat back) 'resize-frame-width!)
    (else #f)))

(define (utterance-id? id)
  (and (string? id) (<= 1 (string-length id) 80)
       (string-every
        (lambda (c) (or (char<=? #\a c #\z) (char<=? #\A c #\Z)
                        (char<=? #\0 c #\9) (string-index "-_.:" c))) id)))
