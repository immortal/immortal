#!/usr/bin/env bash
# Keep Rust files small enough to read in one go.
#
# A file that is over its limit today is listed in scripts/size-baseline.txt
# with its size. It may shrink but not grow, and no other file may pass a limit.
# `--update` rewrites the list; it refuses to raise or add an entry.
set -euo pipefail

cd "${SIZE_CHECK_ROOT:-$(dirname "${BASH_SOURCE[0]}")/..}"
baseline=scripts/size-baseline.txt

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
                print "production", (cut ? cut - 1 : lines), 500, path
                if (cut) print "inline-test", lines - cut + 1, 200, path
            }
            FNR == 1 {
                report()
                path = FILENAME; lines = 0; cut = 0; gate = 0
                test_file = path ~ /(^|\/)(tests|benches)\// || path ~ /(^|\/)tests\.rs$/
            }
            {
                lines = FNR
                if (!cut && gate && $0 ~ /^mod [a-z0-9_]+ \{/) cut = gate
                gate = ($0 == "#[cfg(test)]") ? FNR : 0
            }
            END { report() }
        '
}

over=$(measure | awk '$2 > $3 { print $1, $2, $4 }' | LC_ALL=C sort -k3)

if [[ "${1:-}" != --update ]]; then
    if [[ "$over" == "$(cat "$baseline")" ]]; then
        exit 0
    fi
    echo "file sizes differ from $baseline (limits: 500 production, 800 test, 200 inline test lines):" >&2
    diff <(cat "$baseline") <(printf '%s\n' "$over" | sed '/^$/d') >&2 || true
    echo "split by responsibility what grew; record what shrank with 'just size-update'" >&2
    exit 1
fi

raised=$(awk '
    FILENAME == ARGV[1] { known[$1 " " $3] = $2; next }
    !(($1 " " $3) in known) || $2 > known[$1 " " $3]
' "$baseline" <(printf '%s\n' "$over" | sed '/^$/d'))
if [[ -n "$raised" ]]; then
    printf 'refusing to raise a limit for:\n%s\n' "$raised" >&2
    exit 1
fi
printf '%s\n' "$over" | sed '/^$/d' > "$baseline"
