#!/bin/bash
# Wraps an already signed, notarized and stapled .app in a compressed disk image with an
# Applications shortcut. ditto keeps the signature and the stapled ticket intact.
set -euo pipefail

app=${1:?Expected a packaged .app path}
out=${2:?Expected the .dmg output path}
test -d "$app/Contents/MacOS"
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
ditto "$app" "$stage/$(basename "$app")"
ln -s /Applications "$stage/Applications"
rm -f "$out"
hdiutil create -volname Wiredusk -srcfolder "$stage" -fs HFS+ -format UDZO -ov "$out" >/dev/null
hdiutil verify "$out" >/dev/null
