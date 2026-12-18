#!/usr/bin/env bash
set -euo pipefail
host_dir=$(cd -- "$(dirname -- "$0")" && pwd -P)
out=$(mktemp -d "${TMPDIR:-/tmp}/bkpr-push-payload-test.XXXXXXXX")
trap 'rm -rf -- "$out"' EXIT
javac --release 8 -d "$out" \
    "$host_dir/test/org/json/JSONException.java" \
    "$host_dir/test/org/json/JSONObject.java" \
    "$host_dir/test/org/json/JSONTokener.java" \
    "$host_dir/java/dev/bkpr/android/PushPayload.java" \
    "$host_dir/test/dev/bkpr/android/PushPayloadTest.java"
java -cp "$out" dev.bkpr.android.PushPayloadTest
