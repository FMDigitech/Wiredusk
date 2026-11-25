# Wiredusk brand assets

Wiredusk's mark is a speech bubble carrying a W-shaped wave on a violet-to-indigo plate. These
files are Wiredusk design assets, not Apple, Discord or any other vendor's branding, and no
third-party font is embedded in them.

Palette: Midnight `#21113F`, Deep Violet `#5630A4`, Wire Purple `#7C3AED` and Lavender `#C4B1FF`.
Wire Purple is the interface accent (`design::DEFAULT_PRIMARY_RGB`); white text on it keeps a
4.5:1 contrast ratio.

- `wiredusk-1024.png` is the 1024×1024 master render. `packaging/macos/Wiredusk.icns` and the
  Linux and Windows window icons are resampled from it.
- `wiredusk-tray.png` is the 72×72 black-on-transparent render embedded by `crates/platform` as
  the macOS menu bar template image; macOS tints it per appearance, so only its alpha is used. The
  glyph was taken from the master by luminance.
- The `serein-mark` cell of `assets/icons/atlas.png` carries the same glyph in white and is what
  the interface tints at draw time. The cell keeps its upstream name so merges from Serein stay
  small.

## Upstream Serein artwork

These Serein files are kept unchanged for provenance and are no longer shown by the app:

- `serein.svg`: Serein's full-colour mark on its rounded plate.
- `serein-flat.svg`: flat variant for small or low-colour contexts.
- `serein-mark.svg`: solid white silhouette. `tools/generate-icons.py` rasterizes it into the
  icon atlas as `serein-mark`, so regenerating the atlas with that script restores the Serein
  glyph. Redo the cell from `wiredusk-1024.png` afterwards.

`packaging/windows/Serein.ico` is also an untouched upstream file.
