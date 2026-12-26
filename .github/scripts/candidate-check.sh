#!/usr/bin/env bash
# Require HEAD to differ from the tested candidate only in documents and evidence.
#
# validation/CANDIDATE holds the full SHA the release evidence was collected on.
# Files are allowed by name, so a kind of file nobody thought of is refused.
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"
fail() { echo "::error::$*" >&2; exit 1; }

file=validation/CANDIDATE
[[ -f "$file" ]] || fail "No candidate is recorded in $file."
candidate="$(<"$file")"
[[ "$candidate" =~ ^[0-9a-f]{40}$ ]] || fail "$file must hold one full commit SHA."
git cat-file -e "$candidate^{commit}" 2>/dev/null || fail "The candidate $candidate is not in this repository."
git merge-base --is-ancestor "$candidate" HEAD || fail "The candidate $candidate is not part of this commit's history."

# Without rename detection, moving a source file still shows up as a deletion.
changed="$(git diff --no-renames --name-only "$candidate" HEAD -- . \
    ':(exclude,top,glob)**/*.md' ':(exclude,top)validation')"
if [[ -n "$changed" ]]; then
    printf '%s\n' "$changed" >&2
    fail "These files changed after the candidate $candidate was tested. Choose a new candidate and repeat its evidence."
fi
echo "Only documents and evidence changed since the candidate $candidate."
