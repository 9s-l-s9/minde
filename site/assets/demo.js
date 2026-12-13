// SPDX-License-Identifier: GPL-3.0-or-later
// Keep native controls and file links when JavaScript is unavailable.
const demos = document.querySelectorAll("#demo video");
for (const figure of document.querySelectorAll("#demo figure")) {
  const video = figure.querySelector("video");
  const play = figure.querySelector("button");
  const download = figure.querySelector("figcaption > a");
  video.addEventListener("play", () => {
    for (const other of demos) {
      if (other !== video) other.pause();
    }
  });
  if (!video.canPlayType("video/webm; codecs=vp9")) continue;

  // Keep the original frame unobstructed until the viewer starts playback.
  function startDemo() {
    video.removeEventListener("click", startDemo);
    play.hidden = true;
    download.hidden = false;
    video.controls = true;
    video.focus({ preventScroll: true });
    video.play().catch(() => { /* Keep native controls available for retry. */ });
  }

  video.controls = false;
  download.hidden = true;
  play.hidden = false;
  play.addEventListener("click", startDemo);
  video.addEventListener("click", startDemo);
}
