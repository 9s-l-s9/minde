// SPDX-License-Identifier: GPL-3.0-or-later
// Leave the original still unobstructed until playback. Without JavaScript
// the browser supplies controls and the caption links to the video file.
const video = document.querySelector("#demo video");
const play = document.querySelector("#demo button");
const download = document.querySelector("#demo figcaption a");

function startDemo() {
  video.removeEventListener("click", startDemo);
  play.hidden = true;
  download.hidden = false;
  video.controls = true;
  video.focus({ preventScroll: true });
  video.play().catch(() => { /* Keep native controls available for retry. */ });
}

if (video.canPlayType("video/webm; codecs=vp9")) {
  video.controls = false;
  download.hidden = true;
  play.hidden = false;
  play.addEventListener("click", startDemo);
  video.addEventListener("click", startDemo);
}
