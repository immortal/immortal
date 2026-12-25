#!/usr/bin/env bash
# Exercise bump failure recovery and changelog processing with disposable fixtures.
set -euo pipefail
root=$(git rev-parse --show-toplevel)
temp=$(mktemp -d)
trap 'rm -rf -- "$temp"' EXIT
for phase in baseline candidate; do
    repo="$temp/$phase"
    git init -q -b sandbox "$repo"
    cd "$repo"
    mkdir -p src .justfiles bin
    cp "$root/.justfiles/release.just" .justfiles/
    cat > Cargo.toml <<'TOML'
[package]
name = "bump-fixture"
version = "0.1.0"
edition = "2024"
TOML
    touch src/lib.rs CHANGELOG.md
    cargo generate-lockfile --offline
    cat > .justfile <<'JUST'
import '.justfiles/release.just'
export RELEASE_BUMP_FILES := "CHANGELOG.md"
_release-bump-metadata version:
    @echo "candidate" >> CHANGELOG.md
test:
    #!/bin/bash
    set -eu
    if [[ "$PHASE" == baseline || -f "$EDITOR_REPO/../tested-$PHASE" ]]; then
        echo staged >> "$EDITOR_REPO/CHANGELOG.md"
        git -C "$EDITOR_REPO" add CHANGELOG.md
        echo unstaged >> "$EDITOR_REPO/CHANGELOG.md"
        exit 1
    fi
    touch "$EDITOR_REPO/../tested-$PHASE"
JUST
    cat > bin/cargo-set-version <<'STUB'
#!/bin/sh
sed 's/version = "0.1.0"/version = "0.1.1"/' Cargo.toml > manifest.tmp
mv manifest.tmp Cargo.toml
STUB
    # External watchers and branch overrides belong to the caller, not this fixture.
    printf '#!/bin/sh\nexit 1\n' > bin/pgrep
    chmod +x bin/cargo-set-version bin/pgrep
    git add .
    git -c user.name=Test -c user.email=test@example.org commit -qm initial --no-gpg-sign
    git remote add origin "$repo"
    log="$temp/$phase.log"
    if RELEASE_BUMP_BRANCH=sandbox PHASE=$phase EDITOR_REPO=$repo PATH="$repo/bin:$PATH" just bump >"$log" 2>&1; then
        cat "$log" >&2
        echo "Expected the $phase test gate to reject the bump" >&2
        exit 1
    fi
    if [[ "$(git show :CHANGELOG.md)" != staged || "$(cat CHANGELOG.md)" != $'staged\nunstaged' ]] ||
        ! git diff --exit-code HEAD -- Cargo.toml Cargo.lock; then
        cat "$log" >&2
        echo "The failed $phase test gate did not preserve the expected files" >&2
        exit 1
    fi
    echo "Passed: failed $phase gate preserved the staged and unstaged changes"
done

# Exercise the same helper used by the candidate hook and by GitHub Actions.
mkdir "$temp/notes"
cd "$temp/notes"
changelog() { bash "$root/.github/scripts/changelog.sh" "$@"; }
preamble=$'# Changelog\n\nRelease history.'
previous=$'## [1.2.2] - 2026-01-01\n\n- Previous.'
dependency_note=$'### Changed\n- Updated dependencies.'
printf '%s\n\n%s\n' "$preamble" "$previous" > CHANGELOG.md
changelog release 1.2.3
[[ "$(head -n 3 CHANGELOG.md)" == "$preamble" ]]
[[ "$(changelog notes 1.2.3)" == "$dependency_note" ]]
[[ "$(changelog notes 1.2.2)" == "- Previous." ]]

for pending in "- Ready to ship." ""; do
    printf '%s\n\n## Unreleased\n\n%s\n\n%s\n' "$preamble" "$pending" "$previous" > CHANGELOG.md
    changelog release 1.3.0
    grep -Eq '^## \[1\.3\.0\] - [0-9]{4}-[0-9]{2}-[0-9]{2}$' CHANGELOG.md
    [[ "$(changelog notes 1.3.0)" == "${pending:-$dependency_note}" ]]
    [[ "$(changelog notes 1.2.2)" == "- Previous." ]]
done
cp CHANGELOG.md expected
if changelog release 1.3.0 2>/dev/null || changelog notes 9.9.9 2>/dev/null; then exit 1; fi
cmp expected CHANGELOG.md
echo "Passed: changelog rotation, dependency fallback, and release note extraction"
