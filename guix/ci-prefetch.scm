;;; SPDX-License-Identifier: GPL-3.0-or-later
;;; Run with the verified Guix bootstrap, before guix time-machine.
(use-modules (guix channels) (guix git) (git errors) (git structs))

(define (prefetch channel)
  (define url (channel-url channel))
  (define (fetch ref)
    ;; Savannah can take longer than Guix 1.5's 45-second read timeout
    ;; to prepare the initial pack.  The timeout is in milliseconds.
    (update-cached-checkout url #:ref ref #:check-out? #f
                            #:read-timeout 300000))

  (format (current-error-port) "Fetching ~a...~%" url)
  (let retry ((delays '(5 15)))
    (catch 'git-error
      (lambda ()
        ;; Request the keyring branch first.  A commit-only clone can fall
        ;; back to a Software Heritage snapshot without origin/keyring,
        ;; which cannot be used for Guix channel authentication.
        (when (guix-channel? channel)
          (fetch '(branch . "keyring")))
        (fetch (channel-reference channel)))
      (lambda (key err)
        (unless (and (pair? delays)
                     (not (= (git-error-code err) GIT_ECERTIFICATE))
                     (memv (git-error-class err)
                           (list GITERR_NET GITERR_HTTP GITERR_SSL)))
          (throw key err))
        (format (current-error-port) "Git error: ~a. Retrying in ~as...~%"
                (git-error-message err) (car delays))
        (sleep (car delays))
        (retry (cdr delays))))))

(with-git-error-handling
  (for-each prefetch (load (canonicalize-path (cadr (command-line))))))
