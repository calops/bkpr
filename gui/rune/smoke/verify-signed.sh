#!/usr/bin/env bash
# Verify that SIGNED is UNSIGNED, which verify-apk.sh passed, plus one signature by the expected
# certificate (inside `nix develop --impure .#mobile-rune`).
# Usage: gui/rune/smoke/verify-signed.sh SIGNED UNSIGNED CERTIFICATE_SHA256
set -euo pipefail

(( $# == 3 )) || { sed -n 's/^# Usage: /Usage: /p' "$0" >&2; exit 2; }
signed=$(realpath -e -- "$1")
unsigned=$(realpath -e -- "$2")
certificate=$3
android_dir=$(cd -- "$(dirname -- "$0")/../../android" && pwd -P)
source "$android_dir/apk.sh"
use_sdk

report=$("$build_tools/apksigner" verify --verbose --print-certs "$signed")
for line in 'Verified using v2 scheme (APK Signature Scheme v2): true' \
    'Verified using v3 scheme (APK Signature Scheme v3): true' 'Number of signers: 1' \
    "Signer #1 certificate SHA-256 digest: $certificate"; do
    if ! grep -Fxq -- "$line" <<< "$report"; then
        printf 'FAIL the signature report lacks: %s\n' "$line" >&2
        exit 1
    fi
done
echo 'ok   one v2 and v3 signature by the expected certificate'
"$build_tools/zipalign" -c -P 16 4 "$signed"
echo 'ok   zip alignment'

python3 - "$signed" "$unsigned" <<'PY'
import sys
import zipfile


def entries(path):
    with zipfile.ZipFile(path) as apk:
        names = [info for info in apk.infolist() if not info.is_dir()]
        found = {info.filename: (info.compress_type, info.CRC, apk.read(info)) for info in names}
    if len(found) != len(names):
        sys.exit(f"FAIL {path} repeats an entry")
    return found


# apksigner drops directory entries, which Android ignores.
signed, unsigned = map(entries, sys.argv[1:])
if changed := sorted(name for name in signed.keys() | unsigned.keys() if signed.get(name) != unsigned.get(name)):
    sys.exit(f"FAIL signing changed {changed}")
print(f"ok   the same {len(signed)} files as the verified build")
PY
