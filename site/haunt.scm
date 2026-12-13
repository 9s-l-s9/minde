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

(define (demo name number duration heading text guide link)
  (let ((id (string-append "demo-" name))
        (label (string-append "caption-" name))
        (poster (string-append "assets/" name ".png"))
        (clip (string-append "assets/" name ".webm")))
    `(section (@ (id ,id))
      (h3 ,heading)
      (p (@ (id ,label)) ,@text)
      (figure
       (video (@ (controls "controls") (playsinline "playsinline")
                 (width "1020") (height "510") (preload "none")
                 (poster ,poster) (aria-label ,heading) (aria-describedby ,label))
        (source (@ (src ,clip) (type "video/webm")))
        (a (@ (href ,clip)) ,heading))
       (figcaption
        (span (b "Fig. " ,number ". ") ,(manual guide link))
        (button (@ (type "button") (hidden "hidden") (aria-describedby ,label))
                "Play · " ,duration)
        (a (@ (href ,clip)) "WebM · " ,duration))))))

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
         (p "Minde is a tiling window manager for Linux. You can program the running "
            "desktop in GNU Guile Scheme much as you would extend Emacs in Lisp.")
         (section (@ (id "why"))
          (h2 "Why Minde?")
          (div (@ (id "demo"))
           ,(demo "layout" "1" "13 s" "Edit the layout from inside Emacs"
                  '("Change " (code "1/2") " to " (code "2/3") " in a Scheme expression and evaluate it. "
                    "The window you’re typing in grows to fill two thirds of the screen. "
                    "Change " (code "hsplit") " to " (code "vsplit") " to put the terminal underneath.")
                  "tutorial.md#edit-a-live-layout" "Try the layout")
           ,(demo "solo" "2" "13 s" "Teach Minde a command"
                  '("Define " (code "solo!") " to hide the other windows and leave a margin around "
                    "your editor. It appears immediately in the command palette with the "
                    "description you wrote. Scripts can read it too, through " (code "mindectl help") ".")
                  "tutorial.md#add-a-command-to-the-palette" "Define the command")
           ,(demo "agent" "3" "12 s" "Choose what an agent can do"
                  '("Agents can query Minde for windows, available actions and their results. "
                    "Here " (code "minde-agent") " may only change focus. Two windows match “focus editor”, "
                    "so it leaves both alone. “Focus tests.scm” brings the right editor forward.")
                  "agent-control.md#choose-between-two-editors" "Run the agent example")))
         (section (@ (id "try"))
          (h2 "Getting started")
          (p "With Git and GNU Guix installed, try Minde in a window on your current Wayland or X11 desktop.")
          (pre (code "git clone --recurse-submodules \\\n  https://github.com/9s-l-s9/minde\ncd minde\nguix shell -m manifest.scm -- \\\n  scripts/run-nested"))
          (p "The first build takes time. Focus the empty window. "
             "Press " (kbd "Ctrl+t") ", release both keys, then press " (kbd "Return")
             ". Type " (code "foot") " and press " (kbd "Return") " to open a terminal.")
          (p "Use " (kbd "C-t ?") " for help or " (kbd "C-t s q") " to quit. "
             "Follow the " ,(manual "tutorial.md" "first session guide") " to try a layout with two terminals."))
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
