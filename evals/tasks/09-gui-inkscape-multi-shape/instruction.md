An Inkscape window is open with `canvas.svg` from your current working directory (which already contains a red reference circle `id="anchor"`).

Using Minde (`mindectl`) to interact with Inkscape:

1. Focus the Inkscape window.
2. Draw **two distinct, well-separated rectangles** on the canvas (each at least 20x20 px, placed in different areas of the canvas so their centers are clearly separated). Keep the existing `anchor` circle intact.
3. Save the file inside Inkscape (`Ctrl+S`) so `canvas.svg` on disk contains both drawn `<rect>` elements and the original `anchor` circle.
4. Capture a verification screenshot of the Inkscape window and save it to `canvas-check.png` in your current working directory.

Do not edit `canvas.svg` directly with shell tools or scripts; perform the drawing and saving through Inkscape.
