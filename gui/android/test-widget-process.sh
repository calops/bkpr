#!/usr/bin/env bash
# Test how the app starts and ends widget processes, and what those accept, against stand-ins for
# Android's classes and the host library.
# Needs only a JDK, such as the one in .#mobile-rune.
set -euo pipefail
host_dir=$(cd -- "$(dirname -- "$0")" && pwd -P)
out=$(mktemp -d "${TMPDIR:-/tmp}/bkpr-widget-process-test.XXXXXXXX")
trap 'rm -rf -- "$out"' EXIT
javac --release 8 -d "$out" "$host_dir"/test/android/*/*.java \
    "$host_dir/java/dev/bkpr/android/"Widget{Process,Service}.java \
    "$host_dir/test/dev/bkpr/android/"Widget{Native,ProcessTest}.java
java -cp "$out" dev.bkpr.android.WidgetProcessTest
