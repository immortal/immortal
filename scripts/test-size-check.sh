#!/usr/bin/env bash
# Check scripts/size-check.sh against small repositories made for the purpose.
set -euo pipefail

script="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/size-check.sh"
root=$(mktemp -d)
trap 'rm -rf "$root"' EXIT
export SIZE_CHECK_ROOT="$root"
git -C "$root" init -q
mkdir -p "$root/scripts" "$root/src/thing" "$root/tests"
list="$root/scripts/size-baseline.txt"
: > "$list"

lines() { awk -v n="$1" 'BEGIN { for (i = 0; i < n; i++) print "// line" }'; }
accepts() { "$script" "${@:2}" 2> /dev/null || { echo "size check refused $1" >&2; exit 1; }; }
refuses() { ! "$script" "${@:2}" 2> /dev/null || { echo "size check accepted $1" >&2; exit 1; }; }

lines 500 > "$root/src/lib.rs"
lines 800 > "$root/src/thing/tests.rs"
lines 800 > "$root/tests/contract.rs"
accepts "files at their limits"

lines 501 > "$root/src/lib.rs"
refuses "a production file over its limit"
refuses "a new baseline entry" --update
echo "production 501 src/lib.rs" > "$list"
accepts "a listed file of the listed size"
lines 502 > "$root/src/lib.rs"
refuses "a listed file that grew"
refuses "a raised baseline entry" --update
lines 400 > "$root/src/lib.rs"
refuses "a listed file that shrank unrecorded"
accepts "a lowered baseline" --update
accepts "the lowered baseline"
[[ ! -s "$list" ]]

lines 801 > "$root/tests/contract.rs"
refuses "a test file over its limit"
lines 1 > "$root/tests/contract.rs"

{ lines 500; echo '#[cfg(test)]'; echo 'mod tests {'; lines 197; echo '}'; } > "$root/src/lib.rs"
accepts "200 inline test lines beside 500 production lines"
{ lines 1; echo '#[cfg(test)]'; echo 'mod tests {'; lines 198; echo '}'; } > "$root/src/lib.rs"
refuses "201 inline test lines"
{ lines 499; echo '#[cfg(test)]'; echo 'mod tests;'; } > "$root/src/lib.rs"
refuses "a declared test module that does not count as tests"
