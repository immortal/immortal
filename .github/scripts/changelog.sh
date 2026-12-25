#!/usr/bin/env bash
# Run from the directory containing CHANGELOG.md.
set -euo pipefail

if [[ $# != 2 || ! $2 =~ ^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$ ]]; then
    echo "Usage: changelog.sh release|notes X.Y.Z" >&2
    exit 1
fi
version=$2
file=CHANGELOG.md

case $1 in
    release)
        updated=$(mktemp)
        trap 'rm -f -- "$updated"' EXIT
        awk -v version="$version" -v date="$(date -u +%F)" '
            function fallback() { print "### Changed\n- Updated dependencies.\n" }
            function close_pending() {
                if (pending && !has_notes) fallback()
                pending = 0
            }
            /^## / {
                close_pending()
                if ($2 == "[" version "]" || $2 == version) {
                    print "CHANGELOG.md already contains " version > "/dev/stderr"
                    exit 1
                }
                if (++sections == 1) {
                    print "## [" version "] - " date
                    if ($0 == "## Unreleased") { pending = 1; next }
                    print ""
                    fallback()
                } else if ($0 == "## Unreleased") {
                    print "Unreleased must be the first section" > "/dev/stderr"
                    exit 1
                }
            }
            pending && /[^[:space:]]/ { has_notes = 1 }
            { print }
            END {
                close_pending()
                if (!sections) {
                    if (NR) print ""
                    print "## [" version "] - " date "\n"
                    fallback()
                }
            }
        ' "$file" > "$updated"
        cat "$updated" > "$file"
        ;;
    notes)
        notes=$(awk -v version="$version" '
            /^## / {
                inside = ($2 == "[" version "]" || $2 == version)
                if (inside && ++matches > 1) {
                    print "Duplicate changelog section for " version > "/dev/stderr"
                    exit 1
                }
                next
            }
            inside && (started || /[^[:space:]]/) { print; started = 1 }
        ' "$file")
        [[ -n "$notes" ]] || { echo "No changelog notes for $version" >&2; exit 1; }
        printf '%s\n' "$notes"
        ;;
    *)
        echo "Usage: changelog.sh release|notes X.Y.Z" >&2
        exit 1
        ;;
esac
