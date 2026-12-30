#!/bin/sh
# Siapkan assets runtime APK dari sumber aslinya (workflow melakukan
# hal yang sama). Backend .so: build terpisah, lihat .github/workflows/build.yml.
set -eu
cd "$(dirname "$0")/.."
mkdir -p android-host/app/src/main/assets/runtime/shell
mkdir -p android-host/app/src/main/assets/runtime/backend
cp shell/index.html android-host/app/src/main/assets/runtime/shell/index.html
cp backend/server.mjs android-host/app/src/main/assets/runtime/backend/server.mjs
cp backend/monitor-live.mjs android-host/app/src/main/assets/runtime/backend/monitor-live.mjs
echo "assets runtime siap di android-host/app/src/main/assets/runtime/"
