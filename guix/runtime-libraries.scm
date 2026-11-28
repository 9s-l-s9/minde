;;; SPDX-License-Identifier: GPL-3.0-or-later
;;; Runtime libraries for the compositor's Guix package.

(use-modules (guix packages)
             (guix utils)
             (guix gexp)
             (gnu packages xml)
             (gnu packages freedesktop))

;; Wayland and libxkbcommon use the C ABI. Guix also installs the optional
;; language bindings in the same output. Keep the ABI and upstream version
;; when grafting the C-only library into these consumers and their dependents.
(define libxml2-c
  (package
    (inherit libxml2)
    (inputs (modify-inputs (package-inputs libxml2) (delete "python-minimal")))
    (native-inputs (modify-inputs (package-native-inputs libxml2) (delete "python-minimal")))
    (arguments
     (substitute-keyword-arguments (package-arguments libxml2)
       ((#:configure-flags flags #~'())
        #~(cons "--without-python" #$flags))))))

(define with-runtime-libraries
  (package-input-rewriting
   (list (cons libxml2 (package (inherit libxml2) (replacement libxml2-c))))
   #:deep? #f))

;; The compositor uses the libinput ABI, udev rules and device quirks.
;; Guix also ships diagnostic commands in libinput-minimal's sole output.
(define libinput-runtime
  (package
    (inherit libinput-minimal)
    (name "libinput-runtime")
    (arguments
     (substitute-keyword-arguments (package-arguments libinput-minimal)
       ((#:phases phases)
        `(modify-phases ,phases
           (add-after 'install 'remove-diagnostic-tools
             (lambda* (#:key outputs #:allow-other-keys)
               (let ((out (assoc-ref outputs "out")))
                 (for-each (lambda (dir)
                             (let ((path (string-append out dir)))
                               (when (file-exists? path) (delete-file-recursively path))))
                           '("/bin" "/libexec/libinput" "/share/man" "/share/zsh")))))))))))
