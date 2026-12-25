#!/bin/sh
# Build, smoke-test, and package the four binaries for this host.
#
# Usage: build-archive.sh TARGET COMMIT
#
# Runs natively on every release platform, including inside the FreeBSD virtual
# machines, so it stays within POSIX sh. The archive lands in dist/.
set -eu

target=${1:?Expected a Rust target triple}
commit=${2:?Expected the full commit SHA}
cd "$(dirname "$0")/../.."
version=$(sh .github/scripts/workspace-version.sh)
fail() { echo "::error::$*" >&2; exit 1; }

host=$(rustc -vV | sed -n 's/^host: //p')
[ "$host" = "$target" ] || fail "This compiler builds for $host, not $target."

cargo build --workspace --release --locked
built=${CARGO_TARGET_DIR:-target}/release

name=immortal-$version-$target
rm -rf "dist/$name"
mkdir -p "dist/$name"
for binary in immortal immortalctl immortaldir immortallog; do
    cp "$built/$binary" "dist/$name/"
    reported=$("dist/$name/$binary" --version)
    # The commit is part of the version, so a build without it is refused too.
    [ "$reported" = "$binary $version - $commit" ] ||
        fail "$binary reports '$reported' instead of version $version at $commit."
done
"dist/$name/immortal" --config examples/services/sleep.yml --check-config >/dev/null

cp LICENSE CHANGELOG.md INSTALL.md "dist/$name/"
cp -R contrib "dist/$name/"
rustc -vV >"dist/$name/RUSTC"
# macOS tar would otherwise add AppleDouble files.
COPYFILE_DISABLE=1 tar -C dist -czf "dist/$name.tar.gz" "$name"
rm -rf "dist/$name"
echo "Built dist/$name.tar.gz"
