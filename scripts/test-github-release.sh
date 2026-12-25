#!/usr/bin/env bash
# Exercise the publishing helper against a stand-in for GitHub.
set -euo pipefail
root=$(git rev-parse --show-toplevel)
temp=$(mktemp -d)
trap 'rm -rf -- "$temp"' EXIT
sha=1111111111111111111111111111111111111111
mkdir "$temp/bin"
# State under $GH_STATE: releases.json, assets/, tag (its commit), tags (names).
cat > "$temp/bin/gh" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
echo "$*" >> "$GH_STATE/calls"
case "$*" in
    "api --paginate --slurp "*"/releases?per_page=100") printf '[%s]\n' "$(cat "$GH_STATE/releases.json")" ;;
    "api --paginate "*"/tags?per_page=100"*) cat "$GH_STATE/tags" ;;
    "api -X DELETE "*) echo '[]' > "$GH_STATE/releases.json" ;;
    "release create "*)
        cp dist/* "$GH_STATE/assets/"
        [[ ! -f "$GH_STATE/corrupt" ]] || echo damaged >> "$GH_STATE/assets/SHA256SUMS"
        assets=$(cd "$GH_STATE/assets" && sha256sum -- * |
            jq -Rn '[inputs | split("  ") | {name: .[1], state: "uploaded", digest: ("sha256:" + .[0])}]')
        jq -n --arg tag "$3" --arg sha "$GITHUB_SHA" --rawfile body "$RUNNER_TEMP/notes.md" --argjson assets "$assets" \
            '[{id: 5, tag_name: $tag, draft: true, target_commitish: $sha, body: $body, html_url: "u", assets: $assets}]' \
            > "$GH_STATE/releases.json"
        ;;
    "api -X PATCH "*"draft=false"*)
        echo "$GITHUB_SHA" > "$GH_STATE/tag"
        touch "$GH_STATE/published"
        ;;
    "api "*"/git/ref/tags/1.2.0 "*) cat "$GH_STATE/tag" ;;
    "release download 1.2.0 --dir "*) cp "$GH_STATE/assets/"* "$5/" ;;
    *) echo "Unexpected gh call: $*" >&2; exit 2 ;;
esac
STUB
chmod +x "$temp/bin/gh"

# publish CASE RELEASES [TAGS]: run the helper in a fresh fixture.
publish() {
    export GH_STATE="$temp/$1.state" RUNNER_TEMP="$temp/$1.runner"
    export GITHUB_REPOSITORY=example/fixture GITHUB_SHA=$sha GITHUB_RUN_ID=42 VERSION=1.2.0
    mkdir -p "$GH_STATE/assets" "$RUNNER_TEMP" "$temp/$1/dist" "$temp/$1/.github"
    ln -s "$root/.github/scripts" "$temp/$1/.github/scripts"
    [[ -z "${corrupt:-}" ]] || touch "$GH_STATE/corrupt"
    printf '%s\n' "$2" > "$GH_STATE/releases.json"
    printf '%s\n' "${3:-1.1.0}" > "$GH_STATE/tags"
    echo 2222222222222222222222222222222222222222 > "$GH_STATE/tag"
    echo Notes. > "$RUNNER_TEMP/notes.md"
    cd "$temp/$1"
    echo archive > dist/a.tar.gz
    (cd dist && sha256sum a.tar.gz > SHA256SUMS)
    log="$temp/$1.log"
    status=0
    PATH="$temp/bin:$PATH" bash .github/scripts/github-release.sh > "$log" 2>&1 || status=$?
}
# expect WHAT STATUS published|unpublished
expect() {
    local state=unpublished
    [[ ! -f "$GH_STATE/published" ]] || state=published
    if [[ "$status" != "$2" || "$state" != "$3" ]]; then
        cat "$log" >&2
        echo "$1: status $status, $state; expected status $2, $3" >&2
        exit 1
    fi
    echo "Passed: $1"
}
draft() {
    printf '[{"id": 4, "tag_name": "1.2.0", "draft": true, "target_commitish": "%s", "html_url": "u", "body": "%s"}]' \
        "$sha" "$1"
}

publish first '[]'
expect "a new version is drafted, checked, and published" 0 published
grep -q '^release create 1.2.0 .*--draft --target 1111' "$GH_STATE/calls"
publish own_draft "$(draft "<!-- Release run 42 at $sha -->")"
expect "a draft this run left behind is replaced" 0 published
publish foreign_draft "$(draft "Written by hand.")"
expect "a draft from elsewhere is left alone" 1 unpublished
if grep -q DELETE "$GH_STATE/calls"; then exit 1; fi
corrupt=1 publish corrupt '[]'
expect "a damaged upload stays an unpublished draft" 1 unpublished
publish skipped '[]' 1.0.0
expect "a version that skips one is refused" 1 unpublished
publish old_style '[]' v1.1.0
expect "the older v-prefixed tags still count as earlier releases" 0 published
publish old_skipped '[]' v1.0.0
expect "a version that skips one after a v-prefixed tag is refused" 1 unpublished
publish moved_tag '[{"id": 4, "tag_name": "1.2.0", "draft": false}]'
expect "a published tag at another commit is refused" 1 unpublished
