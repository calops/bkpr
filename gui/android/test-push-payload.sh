#!/usr/bin/env bash
set -euo pipefail
host_dir=$(cd -- "$(dirname -- "$0")" && pwd -P)
cache="$host_dir/../../target/gui-android/unifiedpush"
bash "$host_dir/fetch-maven.sh" "$cache" 'org/commonmark/*'
commonmark="$cache/commonmark-0.33.0.jar:$cache/commonmark-ext-gfm-strikethrough-0.33.0.jar"
out=$(mktemp -d "${TMPDIR:-/tmp}/bkpr-push-payload-test.XXXXXXXX")
trap 'rm -rf -- "$out"' EXIT
javac --release 8 -classpath "$commonmark" -d "$out" \
    "$host_dir/test/org/json/JSONException.java" \
    "$host_dir/test/org/json/JSONObject.java" \
    "$host_dir/test/org/json/JSONTokener.java" \
    "$host_dir/java/dev/bkpr/android/"{PushPayload,NotificationMarkdown}.java \
    "$host_dir/test/dev/bkpr/android/"{PushPayload,NotificationMarkdown}Test.java
java -cp "$out:$commonmark" dev.bkpr.android.PushPayloadTest
java -cp "$out:$commonmark" dev.bkpr.android.NotificationMarkdownTest
