A GIMP window is open with `source.png` from your current working directory. The image is 300x160 with a solid green left half and a solid yellow right half. A placeholder file `banner.png` already exists in your current working directory.

Using Minde (`mindectl`) to interact with GIMP:

1. Focus the GIMP window.
2. Rotate the image 90 degrees clockwise inside GIMP (so it becomes 160x300 with a green top half and a yellow bottom half).
3. Export the rotated image through GIMP's `Export As...` dialog to `banner.png` in your current working directory, replacing the existing placeholder file.

Do not edit `banner.png` directly with shell tools or scripts; perform the rotation and export through GIMP.
