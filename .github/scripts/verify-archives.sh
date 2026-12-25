#!/usr/bin/env bash
# Require exactly one sound archive per release platform in dist/, then write
# SHA256SUMS. Keep the list in step with the jobs in release.yml.
set -euo pipefail

version=${1:?Usage: verify-archives.sh VERSION COMMIT}
commit=${2:?Usage: verify-archives.sh VERSION COMMIT}
targets=(
    aarch64-apple-darwin
    aarch64-unknown-freebsd
    aarch64-unknown-linux-gnu
    x86_64-unknown-freebsd
    x86_64-unknown-linux-gnu
)
declare -A kinds=(
    [aarch64-apple-darwin]='Mach-O 64-bit.*arm64'
    [aarch64-unknown-freebsd]='ELF 64-bit.*aarch64.*FreeBSD'
    [aarch64-unknown-linux-gnu]='ELF 64-bit.*aarch64.*GNU/Linux'
    [x86_64-unknown-freebsd]='ELF 64-bit.*x86-64.*FreeBSD'
    [x86_64-unknown-linux-gnu]='ELF 64-bit.*x86-64.*GNU/Linux'
)
fail() { echo "::error::$*" >&2; exit 1; }

expected="$(printf "immortal-$version-%s.tar.gz\n" "${targets[@]}" | LC_ALL=C sort)"
actual="$(find dist -mindepth 1 -maxdepth 1 -printf '%f\n' | LC_ALL=C sort)"
[[ "$actual" == "$expected" ]] || {
    diff <(echo "$expected") <(echo "$actual") >&2 || true
    fail "The built archives differ from the expected set."
}

work="$(mktemp -d)"
trap 'rm -rf -- "$work"' EXIT
for target in "${targets[@]}"; do
    name="immortal-$version-$target"
    tar -C "$work" -xzf "dist/$name.tar.gz"
    for binary in immortal immortalctl immortaldir immortallog; do
        [[ -x "$work/$name/$binary" ]] || fail "$name has no executable $binary."
        kind="$(file -b "$work/$name/$binary")"
        [[ "$kind" =~ ${kinds[$target]} ]] || fail "$name/$binary is '$kind'."
        # Every binary embeds its commit, including those this host cannot run.
        grep -aqF "$commit" "$work/$name/$binary" || fail "$name/$binary was not built from $commit."
    done
    for file in LICENSE CHANGELOG.md INSTALL.md RUSTC contrib/systemd contrib/freebsd contrib/launchd; do
        [[ -e "$work/$name/$file" ]] || fail "$name lacks $file."
    done
    echo "$name: $(sed -n 1p "$work/$name/RUSTC")"
done
if [[ "$(uname -s)-$(uname -m)" == Linux-x86_64 ]]; then
    reported="$("$work/immortal-$version-x86_64-unknown-linux-gnu/immortal" --version)"
    [[ "$reported" == "immortal $version - $commit" ]] || fail "The Linux archive reports '$reported'."
fi
(cd dist && sha256sum -- *.tar.gz > SHA256SUMS)
cat dist/SHA256SUMS
