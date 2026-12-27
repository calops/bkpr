#!/usr/bin/env bash
# Inspect the packaged ELF and resolve libraries without entering main or loading a driver.
set -euo pipefail
export LC_ALL=C
program=$(readlink -f -- "$1")
interpreter=$(readelf -lW "$program" | sed -n 's/^.*Requesting program interpreter: \([^]]*\)\].*$/\1/p')
runpath=$(readelf -dW "$program" | sed -n 's/^.*(RUNPATH).*\[\([^]]*\)\].*$/\1/p')
if [[ "$interpreter" != /nix/store/* || ! -x "$interpreter" ]]; then
    echo "Missing Nix ELF interpreter for $program: $interpreter" >&2
    exit 1
fi
env -i "$interpreter" --verify "$program"

# Vulkan is opened by name at runtime, so the ordinary dependency list would
# not detect losing its RUNPATH entry. Resolve it by soname in list-only mode.
soname=libvulkan.so.1
libraries=$(env -i "$interpreter" --inhibit-cache --preload "$soname" --list "$program")
printf 'Interpreter: %s\nRUNPATH: %s\n%s\n' "$interpreter" "$runpath" "$libraries"
awk '$2 == "=>" && $3 !~ /^\/nix\/store\// { bad = 1 } END { exit bad }' <<< "$libraries"
vulkan=$(awk -v soname="$soname" '$1 == soname && $2 == "=>" { print $3 }' <<< "$libraries")
IFS=: read -r -a directories <<< "$runpath"
for directory in "${directories[@]}"; do
    if [[ "$directory" == /nix/store/* && "$vulkan" == "$directory/$soname" && -r "$vulkan" ]]; then
        exit 0
    fi
done
echo "$soname did not resolve from the packaged RUNPATH: $vulkan" >&2
exit 1
