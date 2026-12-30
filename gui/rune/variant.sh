# What each kind of Rune APK is, shared by build-apk.sh and smoke/verify-apk.sh. Source it after
# setting `host_dir` to gui/rune, `variant` (official or experiment) and `origin` (local or ci).

# Name the app after the Bkpr release in the root Cargo.toml. Android refuses an update with a
# lower code, so the code grows with every release: 1.23.4 has 1023004. Releases up to 0.23.0
# all had code 1.
set_release_version() {
    local version
    version=$(sed -nE 's/^version = "([0-9]+\.[0-9]{1,3}\.[0-9]{1,3})(-[^"]*)?"$/\1\2/p' "$host_dir/../../Cargo.toml")
    if [[ ! $version =~ ^([0-9]+)\.([0-9]+)\.([0-9]+)(-[0-9A-Za-z.-]+)?$ ]]; then
        printf 'Cargo.toml does not contain one release version\n' >&2
        return 1
    fi
    version_name=$version
    version_code=$((10#${BASH_REMATCH[1]} * 1000000 + 10#${BASH_REMATCH[2]} * 1000 + 10#${BASH_REMATCH[3]}))
}

case "$variant" in
    official) package=dev.bkpr label=bkpr name=bkpr-mobile; set_release_version || exit 1 ;;
    # Increase for each green phone preview, independently of official releases.
    experiment) package=dev.bkpr.rune.experiment label='Bkpr (Rune experiment)' name=bkpr-rune version_code=20 version_name=0.1.16 ;;
    *) printf 'Unknown variant: %s (official or experiment)\n' "$variant" >&2; exit 2 ;;
esac
case "$origin" in
    local|ci) ;;
    *) printf 'Unknown origin: %s (local or ci)\n' "$origin" >&2; exit 2 ;;
esac

# Choose the launcher icon; call it after sourcing gui/android/apk.sh.
set_launcher_style() {
    if [[ $origin == local ]]; then launcher_style=$host_dir/android/local-launcher.css; fi
}
