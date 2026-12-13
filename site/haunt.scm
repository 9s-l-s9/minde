;;; SPDX-License-Identifier: GPL-3.0-or-later

(use-modules (haunt artifact)
             (haunt builder assets)
             (haunt html)
             (haunt site))

(define %source "https://github.com/9s-l-s9/minde")
(define %tagline
  "A self-documenting, programmable Wayland desktop for humans and agents")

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
        (title "minde — " ,%tagline)
        (meta (@ (name "description")
                 (content "Explore Minde’s StumpWM-style frames, program the running desktop in GNU Guile Scheme and give scripts and agents access to the same commands.")))
        (link (@ (rel "icon") (href "assets/frames.svg")))
        (link (@ (rel "stylesheet") (href "assets/site.css")))
        (script (@ (src "assets/demo.js") (defer "defer")) ""))
       (body
        (header (@ (class "site"))
         (a (@ (class "name") (href "./"))
            (img (@ (src "assets/frames.svg") (width "24") (height "20") (alt "")))
            "minde")
         (nav (@ (aria-label "Main"))
          (a (@ (href "#why")) "Why Minde?")
          ,(manual "index.md" "Manual")
          (a (@ (href ,%source)) "Source")))
        (main
         (h1 ,%tagline)
         (p "Minde is a tiling compositor with GNU Guile built in. "
            "The commands behind your keys are Scheme procedures you can call and combine.")
         (figure (@ (id "demo"))
          (video (@ (controls "controls") (playsinline "playsinline")
                    (width "920") (height "516") (preload "none")
                    (poster "assets/pair.png") (aria-label "Pairing Emacs with a terminal in Minde")
                    (aria-describedby "caption"))
           (source (@ (src "assets/pair.webm") (type "video/webm")))
           (a (@ (href "assets/pair.webm")) "Watch the recording"))
          (figcaption
           (span (@ (id "caption")) "Emacs starts alone. The custom shortcut "
                 (kbd "C-t b") " brings a hidden terminal alongside it.")
           (button (@ (type "button") (hidden "hidden")) "Play demo · 19 s")
           (a (@ (href "assets/pair.webm")) "WebM · 19 s")))
         (details
          (summary "Read the demo transcript")
          (p "The recording starts with two windows in one frame. Emacs shows the definition of "
             (code "pair!") ". The other window runs " (code "mindectl repl") ".")
          (p "After " (kbd "C-t f h") ", " (kbd "C-t l") " and " (kbd "C-t p")
             ", the terminal appears on the right. Evaluating " (code "(window-title 1)")
             " returns " (code "\"Emacs\"") ".")
          (p (kbd "C-t h") " focuses Emacs. " (kbd "C-t f o") " restores a single frame. "
             (kbd "C-t b") " runs the example binding and brings the same terminal back."))
         (section (@ (id "why"))
          (h2 "Why Minde?")
          (ul (@ (class "benefits"))
           (li (@ (id "frames"))
            (p (strong "Keep your layout. ") "Leave Emacs on the left. In the right "
               ,(manual "concepts.md" "frame") ", press " (kbd "C-t p")
               " to bring in a hidden window without moving Emacs.")
            (details
             (summary "See the steps from the demo")
             (ol (@ (class "steps"))
              ,(step "split" "C-t f h" "Split the frame into two columns.")
              ,(step "right" "C-t l" "Focus the empty frame on the right.")
              ,(step "right pair" "C-t p" "Pull the hidden terminal into it."))))
           (li (@ (id "scheme"))
            (p (strong "Program Minde live. ") "In " (code "mindectl repl") ", type "
               (code "(describe-api \"focus\")") " to find " (code "focus-next-frame!")
               ", the second step of the shortcut.")
            (details
             (summary "Read the Scheme behind C-t b")
             (pre (code "(define (pair!)\n  (split-frame-horizontal!)\n  (focus-next-frame!)\n  (pull-hidden-next!))\n\n(bind-prefix-key! \"b\" pair!\n  \"Show both windows\")"))
             (p "The binding takes effect immediately. "
                ,(manual "tutorial.md#pair-two-windows" "Try it with two terminals") ".")))
           (li (@ (id "agents"))
            (p (strong "Let agents inspect commands. ") "Type " (code ",help focus-window!")
               " at the Scheme prompt. An agent can read the command’s arguments and effects as JSON.")
            (details
             (summary "Inspect a window command")
             (pre (code "mindectl help focus-window! --json"))
             (p "The command takes a window ID. An agent can "
                ,(manual "agent-control.md#call-an-action-and-check-its-result" "check which window received focus")
                " and pass the desktop revision to reject stale requests.")))))
         (section (@ (id "try"))
          (h2 "Getting started")
          (p "With Git and GNU Guix installed, try Minde in a window on your current Wayland or X11 desktop.")
          (pre (code "git clone --recurse-submodules \\\n  https://github.com/9s-l-s9/minde\ncd minde\nguix shell -m manifest.scm -- \\\n  scripts/run-nested"))
          (p "The first build takes time. Focus the empty window. "
             "Press " (kbd "Ctrl+t") ", release both keys, then press " (kbd "Return")
             ". Type " (code "foot") " and press " (kbd "Return") " to open a terminal.")
          (p "Use " (kbd "C-t ?") " for help or " (kbd "C-t s q") " to quit. "
             "To reproduce the demo, follow the " ,(manual "tutorial.md" "first session guide") "."))
         (section
          (h2 "Contributing")
          (p "Read the " (a (@ (href ,(string-append %source "/blob/main/CONTRIBUTING.md"))) "contributor guide")
             " and run " (code "guix shell -m manifest.scm -- ./check") " before committing."))
         (section
          (h2 "Inspiration")
          (p "Minde brings the frames and prefix keys of "
             (a (@ (href "https://stumpwm.github.io/")) "StumpWM")
             " to Wayland. Like buffers in "
             (a (@ (href "https://www.gnu.org/software/emacs/")) "GNU Emacs")
             ", windows can come and go while the splits stay in place."))
         (section
          (h2 "Further reading")
          (dl
           (dt "Keys") (dd ,(manual "generated/keybindings.md" "Prefix keys and contextual help"))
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
