// SPDX-License-Identifier: GPL-3.0-or-later
// Keep the poster readable until play. Native controls also work without JS.
const video = document.querySelector("#demo video");
const play = document.querySelector("#demo button");

if (video.canPlayType("video/webm; codecs=vp9")) {
  video.controls = false;
  play.hidden = false;
  play.addEventListener("click", () => {
    play.hidden = true;
    video.controls = true;
    video.focus({ preventScroll: true });
    video.play().catch(() => { /* Keep native controls available for retry. */ });
  });
}
