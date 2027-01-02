#!/usr/bin/env bash
# Require every test that TRACEABILITY.md names to exist.
#
# A name counts as a test when it has at least three underscores. It may be a
# function or a test target.
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."

missing=0
while IFS= read -r name; do
    if ! git grep --untracked -qwE "(fn|mod) $name" -- '*.rs' &&
        [[ -z "$(git ls-files --cached --others --exclude-standard -- "*/$name.rs" "*/$name/*")" ]]; then
        echo "TRACEABILITY.md names a test that does not exist: $name" >&2
        missing=1
    fi
done < <(grep -oE '`([a-z_]+::)*[a-z][a-z0-9]*(_[a-z0-9]+){3,}`' TRACEABILITY.md | tr -d '`' | sed 's/.*:://' | sort -u)
exit "$missing"
