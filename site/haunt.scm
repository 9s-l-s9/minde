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
         (p "Minde is a window manager for Linux. You choose how to divide the screen "
            "and which window to show in each part.")
         (figure (@ (id "demo"))
          (video (@ (controls "controls") (playsinline "playsinline")
                    (width "920") (height "460") (preload "none")
                    (poster "assets/field-notes.png") (aria-label "Writing with field notes beside the draft")
                    (aria-describedby "caption"))
           (source (@ (src "assets/field-notes.webm") (type "video/webm")))
           (a (@ (href "assets/field-notes.webm")) "Watch the recording"))
          (figcaption
           (span (@ (id "caption")) (b "Fig. 1. ") "Checking a detail in the field notes "
                 "without losing your place in the draft.")
           (button (@ (type "button") (hidden "hidden")) "Play demo · 10 s")
           (a (@ (href "assets/field-notes.webm")) "WebM · 10 s")))
         (section (@ (id "why"))
          (h2 "Why Minde?")
          (ul (@ (class "benefits"))
           (li (@ (id "frames"))
            (p (strong "Keep a reference in view. ") "Read a paper on the left. On the right, "
               "switch between your notes and a browser. The paper stays put.")
            (details
             (summary "How the windows fit together")
             (p "Each part of the screen is a " ,(manual "concepts.md" "frame")
                ". A frame can hold several windows and show one at a time. "
                "Here’s how to bring a second window into view using the default keys.")
             (ol (@ (class "steps"))
              ,(step "split" "C-t f h" "Split the screen into two columns.")
              ,(step "right" "C-t l" "Focus the empty frame on the right.")
              ,(step "right pair" "C-t p" "Bring a hidden window into it."))))
           (li (@ (id "scheme"))
            (p (strong "Make your own shortcuts. ") "If you often put a terminal next to your editor, "
               "you can teach Minde to do that with a single shortcut. "
               "Try it while your programs are running.")
            (details
             (summary "See the shortcut in GNU Guile Scheme")
             (p "In the demo, " (kbd "C-t b") " brings up the field notes. "
                "The same code works with any two windows sharing a frame.")
             (pre (code "(define (pair!)\n  (split-frame-horizontal!)\n  (focus-next-frame!)\n  (pull-hidden-next!))\n\n(bind-prefix-key! \"b\" pair!\n  \"Show both windows\")"))
             (p "To explore the available commands, run " (code "mindectl repl")
                " and type " (code "(describe-api \"focus\")") ". "
                ,(manual "tutorial.md#pair-two-windows" "Try it with two terminals") ".")))
           (li (@ (id "agents"))
            (p (strong "Let an agent check its work. ") "A script or agent can ask Minde which windows "
               "are open, bring your browser to the front and check which window now has focus.")
            (details
             (summary "How an agent finds the right command")
             (p "Type " (code ",help focus-window!") " at the Scheme prompt. "
                "An agent can read the same help as JSON.")
             (pre (code "mindectl help focus-window! --json"))
             (p "The help tells the agent to supply a window ID. Minde "
                ,(manual "agent-control.md#call-an-action-and-check-its-result" "reports which window received focus")
                " so the agent can compare the two IDs.")))))
         (section (@ (id "try"))
          (h2 "Getting started")
          (p "With Git and GNU Guix installed, try Minde in a window on your current Wayland or X11 desktop.")
          (pre (code "git clone --recurse-submodules \\\n  https://github.com/9s-l-s9/minde\ncd minde\nguix shell -m manifest.scm -- \\\n  scripts/run-nested"))
          (p "The first build takes time. Focus the empty window. "
             "Press " (kbd "Ctrl+t") ", release both keys, then press " (kbd "Return")
             ". Type " (code "foot") " and press " (kbd "Return") " to open a terminal.")
          (p "Use " (kbd "C-t ?") " for help or " (kbd "C-t s q") " to quit. "
             "To try the shortcut with two terminals, follow the " ,(manual "tutorial.md" "first session guide") "."))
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
