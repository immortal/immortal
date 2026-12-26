#!/usr/bin/env bash
# Exercise the candidate check in a disposable repository.
set -euo pipefail
root=$(git rev-parse --show-toplevel)
temp=$(mktemp -d)
trap 'rm -rf -- "$temp"' EXIT
git init -q "$temp/repo"
cd "$temp/repo"
commit() {
    git add -A
    git -c user.name=Test -c user.email=test@example.org commit -qm "$1" --no-gpg-sign
}
# expect STATUS WHAT
expect() {
    local status=0
    bash "$root/.github/scripts/candidate-check.sh" > "$temp/log" 2>&1 || status=$?
    if [[ "$status" != "$1" ]]; then
        cat "$temp/log" >&2
        echo "$2: status $status, expected $1" >&2
        exit 1
    fi
    echo "Passed: $2"
}
mkdir -p crates/core contrib validation/evidence/run
touch README.md Cargo.toml Cargo.lock rust-toolchain.toml crates/core/lib.rs contrib/immortal.service
commit candidate
candidate=$(git rev-parse HEAD)
expect 1 "a missing candidate is refused"

echo "$candidate" > validation/CANDIDATE
echo results > validation/results.tsv
echo notes > README.md
echo guide > contrib/README.md
commit record
expect 1 "a candidate without evidence is refused"
printf 'commit\t%s\n' "$candidate" > validation/evidence/run/metadata.txt
commit evidence
expect 0 "documents and evidence may change"
evidence=$(git rev-parse HEAD)

for file in crates/core/lib.rs Cargo.toml Cargo.lock rust-toolchain.toml contrib/immortal.service build.sh; do
    echo changed > "$file"
    commit "change $file"
    expect 1 "a change to $file is refused"
    git reset -q --hard "$evidence"
done
echo changed > crates/core/lib.rs
expect 1 "an uncommitted change is refused"
git reset -q --hard "$evidence"
touch build.sh
expect 1 "an untracked file is refused"
rm build.sh

echo changed > crates/core/lib.rs
commit untested
git rev-parse HEAD > validation/CANDIDATE
commit repoint
expect 1 "pointing at a later commit without evidence is refused"
printf 'commit=%s\n' "$(cat validation/CANDIDATE)" > validation/evidence/run/metadata.txt
commit retest
expect 0 "a new candidate with its own evidence is accepted"
git reset -q --hard "$evidence"

git mv crates/core/lib.rs validation/lib.rs
commit move
expect 1 "moving a source file among the evidence is refused"
git reset -q --hard "$evidence"

echo main > validation/CANDIDATE
commit name
expect 1 "a branch name is not a candidate"
git reset -q --hard "$evidence"
other=$(git -c user.name=Test -c user.email=test@example.org commit-tree --no-gpg-sign -m other "HEAD^{tree}")
echo "$other" > validation/CANDIDATE
commit unrelated
expect 1 "a commit outside the history is refused"
