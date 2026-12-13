;;; SPDX-License-Identifier: GPL-3.0-or-later

(use-modules (haunt artifact)
             (haunt builder assets)
             (haunt html)
             (haunt site))

(define %source "https://github.com/9s-l-s9/minde")

(define (manual path text)
  `(a (@ (href ,(string-append %source "/blob/main/doc/" path))) ,text))

(define (step state keys action)
  `(li (span (@ (class ,(string-append "frames " state)) (aria-hidden "true")))
       (kbd ,keys) (span ,action)))

(define (landing-page site posts)
  (list
   (serialized-artifact
    "index.html"
    `((doctype "html")
      (html (@ (lang "en") (class "cyberspace"))
       (head
        (meta (@ (charset "utf-8")))
        (meta (@ (name "viewport") (content "width=device-width, initial-scale=1")))
        (title "minde — A programmable Wayland desktop")
        (meta (@ (name "description")
                 (content "A tiling Wayland compositor with StumpWM-style frames and live GNU Guile Scheme. Watch a new command take shape, then try it in a window.")))
        (link (@ (rel "icon") (href "assets/frames.svg")))
        (link (@ (rel "stylesheet") (href "assets/site.css")))
        (script (@ (src "assets/demo.js") (defer "defer")) ""))
       (body
        (header (@ (class "site"))
         (a (@ (class "name") (href "./"))
            (img (@ (src "assets/frames.svg") (width "24") (height "20") (alt "")))
            "minde")
         (nav (@ (aria-label "Main"))
          (a (@ (href "#try")) "Try it")
          ,(manual "index.md" "Manual")
          (a (@ (href ,%source)) "Source")))
        (main
         (h1 "A programmable Wayland desktop")
         (p "Minde pairs StumpWM’s tiling model with GNU Guile. "
            "Give your window manager a new command in Scheme while your applications keep running.")
         (figure (@ (id "demo"))
          (div (@ (class "player"))
           (video (@ (controls "controls") (playsinline "playsinline")
                     (width "920") (height "516") (preload "none")
                     (poster "assets/pair.png") (aria-label "Pairing Emacs with a terminal in Minde")
                     (aria-describedby "caption"))
            (source (@ (src "assets/pair.webm") (type "video/webm")))
            (a (@ (href "assets/pair.webm")) "Watch the recording"))
           (button (@ (type "button") (hidden "hidden") (aria-label "Play the 19-second demo"))
                   (span "Play demo")))
          (figcaption (@ (id "caption"))
           (span (a (@ (href "#demo")) (b "Fig. 1")) "  Emacs and a live Scheme prompt, side by side.")
           (a (@ (href "assets/pair.webm")) "WebM · 19 s")))
         (section (@ (id "try"))
          (h2 "Try it in a window")
          (p "With Git and GNU Guix installed, build Minde and open it "
             "inside your current Wayland or X11 desktop.")
          (pre (code "git clone --recurse-submodules \\\n  https://github.com/9s-l-s9/minde\ncd minde\nguix shell -m manifest.scm -- \\\n  scripts/run-nested"))
          (p "The first build takes time. Focus the empty Minde window. "
             "Press " (kbd "Ctrl+t") ", release both keys, then press " (kbd "Return")
             ". Type " (code "foot") " and press " (kbd "Return") " again. "
             "Repeat to open a second terminal. The first is still running behind it."))
         (section (@ (id "frames"))
          (h2 "Two windows, one frame")
          (p "Think of the terminals as Emacs buffers. A " (em "frame")
             " is the part of the screen where you show one of them. "
             "Use the prefix " (kbd "C-t") " before each command.")
          (ol (@ (class "steps"))
           ,(step "split" "C-t f h" "Split the frame into two columns.")
           ,(step "right" "C-t l" "Focus the empty frame on the right.")
           ,(step "right pair" "C-t p" "Pull the hidden terminal into it."))
          (p "Both terminals are visible. Press " (kbd "C-t f o")
             " to return to one frame, or " (kbd "C-t s q") " to quit with confirmation."))
         (section (@ (id "scheme"))
          (h2 "Make it one command")
          (p "Back in one frame, run " (code "scripts/mindectl repl")
             " from the checkout in a terminal inside Minde. Enter these two expressions at the "
             (code "minde>") " prompt.")
          (pre (code "(define (pair!)\n  (split-frame-horizontal!)\n  (focus-next-frame!)\n  (pull-hidden-next!))\n\n(bind-prefix-key! \"b\" pair!\n  \"Show both windows\")"))
          (p "Now press " (kbd "C-t b") ". The split and the second terminal return together. "
             "To keep the shortcut, add these expressions to your "
             ,(manual "configuration.md#load-order" "personal init file") " after the bundled init.")
          (details
           (summary "Read the demo transcript")
           (p "The recording starts with two windows in one frame. Emacs shows the definition of "
              (code "pair!") ". The other window runs " (code "mindectl repl") ".")
           (p "After " (kbd "C-t f h") ", " (kbd "C-t l") " and " (kbd "C-t p")
              ", the terminal appears on the right. Evaluating " (code "(window-title 1)")
              " returns " (code "\"Emacs\"") ".")
           (p (kbd "C-t h") " focuses Emacs. " (kbd "C-t f o") " restores a single frame. "
              (kbd "C-t b") " runs the example binding and brings the same terminal back.")))
         (section
          (h2 "Further reading")
          (p "Minde is a release candidate. Start with the "
             ,(manual "tutorial.md" "first session guide") " or follow a familiar topic.")
          (dl
           (dt "StumpWM") (dd ,(manual "concepts.md" "Groups, heads and frames"))
           (dt "Emacs") (dd ,(manual "generated/keybindings.md" "Prefix keys and contextual help"))
           (dt "Guile") (dd ,(manual "generated/api-reference.md" "Scheme procedures and their source"))
           (dt "Agents") (dd ,(manual "agent-control.md" "Discover actions and verify results"))
           (dt "Guix") (dd ,(manual "releasing.md" "Packages and builds"))
           (dt "Wayland") (dd ,(manual "capability-matrix.md" "Supported protocols and limitations")))))
        (footer
         (span (i "minde") " · "
               (a (@ (href "https://vlasisku.lojban.org/minde")) "to command") " in Lojban")
         (span (a (@ (href ,(string-append %source "/blob/main/COPYING"))) "GPL-3.0-or-later")
               " · " (a (@ (href "assets/fonts/LICENSE.txt")) "Fonts"))))))
    sxml->html)))

(site #:title "Minde"
      #:domain "9s-l-s9.github.io/minde"
      #:builders (list landing-page (static-directory "assets"))
      #:build-directory "_site")
