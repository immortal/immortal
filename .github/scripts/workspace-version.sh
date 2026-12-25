#!/bin/sh
# Print the version every Immortal crate shares, from the workspace manifest.
set -eu
version=$(awk -F'"' '
    /^\[/ { inside = ($0 == "[workspace.package]") }
    inside && /^version = / { print $2; exit }
' "$(dirname "$0")/../../Cargo.toml")
[ -n "$version" ] || { echo "Cargo.toml has no workspace version." >&2; exit 1; }
printf '%s\n' "$version"
