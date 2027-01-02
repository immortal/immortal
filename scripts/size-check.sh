#!/usr/bin/env bash
# Keep Rust files small enough to read in one go: no file may pass its limit.
set -euo pipefail

cd "${SIZE_CHECK_ROOT:-$(dirname "${BASH_SOURCE[0]}")/..}"

# One line for each measurement: kind, lines, limit, path.
measure() {
    git ls-files -z --cached --others --exclude-standard -- '*.rs' |
        while IFS= read -r -d '' file; do
            [[ ! -f "$file" ]] || printf '%s\0' "$file"
        done |
        xargs -0 awk '
            function report() {
                if (path == "") return
                if (test_file) { print "test", lines, 800, path; return }
                print "production", (cut ? lines - (end - cut + 1) : lines), 500, path
                if (cut) print "inline-test", end - cut + 1, 200, path
            }
            FNR == 1 {
                report()
                path = FILENAME; lines = 0; cut = 0; end = 0; gate = 0
                test_file = path ~ /(^|\/)(tests|benches)\// || path ~ /(^|\/)tests\.rs$/
            }
            {
                lines = FNR
                # The inline tests end with their module; what follows is code.
                if (cut && !end && $0 == "}") end = FNR
                if (!cut && gate && $0 ~ /^mod [a-z0-9_]+ \{/) cut = gate
                gate = ($0 == "#[cfg(test)]") ? FNR : 0
            }
            END { report() }
        '
}

over=$(measure | awk '$2 > $3 { printf "%s: %d %s lines, limit %d\n", $4, $2, $1, $3 }' | LC_ALL=C sort)
if [[ -n "$over" ]]; then
    printf '%s\n' "$over" "split by responsibility what grew" >&2
    exit 1
fi
