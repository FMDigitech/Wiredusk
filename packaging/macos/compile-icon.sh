#!/bin/sh
# Stage the application icon. Wiredusk targets macOS releases (including Hackintosh installs)
# that read the classic ICNS, so no asset catalog is compiled.
set -eu
resources="$1"
mkdir -p "$resources"
cp packaging/macos/Wiredusk.icns "$resources/Wiredusk.icns"
