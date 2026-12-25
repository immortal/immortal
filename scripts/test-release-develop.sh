#!/usr/bin/env bash
# Exercise `just release` against a stand-in for GitHub: a run that cannot be
# read yet, reuse of a run, and recovery after failed jobs.
set -euo pipefail
root=$(git rev-parse --show-toplevel)
real_git=$(command -v git)
temp=$(mktemp -d)
trap 'rm -rf -- "$temp"' EXIT

mkdir "$temp/bin"
# origin is a local repository; the script only has to believe it is on GitHub.
cat > "$temp/bin/git" <<STUB
#!/bin/sh
if [ "\$1" = remote ] && [ "\$2" = get-url ]; then
    echo "https://github.com/example/fixture.git"
    exit 0
fi
exec "$real_git" "\$@"
STUB
printf '#!/bin/sh\nexit 0\n' > "$temp/bin/sleep"
# The stand-in keeps its state in files under $GH_STATE:
#   runs.json  the Release runs listed for the commit
#   unread     how many reads of the dispatched run answer 404 before the
#              watch can start
#   lost       how many times the watch loses the run before it follows it
#   blind      how many reads of the run's state answer 404 after a watch
#   outcome    the conclusion the followed run ends with
#   says       what the watch reports, when it differs from the outcome
#   release    the published release of the tag, when there is one
#   stale      how many reads after a retry still report the previous attempt
# Like gh, it prints the body of an error and exits with 1.
cat > "$temp/bin/gh" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
echo "$*" >> "$GH_STATE/calls"
take() { # Count down the file $1; succeed while it was above zero.
    local left
    left=$(cat "$GH_STATE/$1")
    (( left > 0 )) || return 1
    echo $((left - 1)) > "$GH_STATE/$1"
}
not_found() {
    echo '{"message":"Not Found","status":"404"}'
    echo "gh: Not Found (HTTP 404)" >&2
    exit 1
}
filter=.
silent=
args=("$@")
for i in "${!args[@]}"; do
    case "${args[$i]}" in
        --jq) filter=${args[$((i + 1))]} ;;
        --silent) silent=1 ;;
    esac
done
case "$*" in
    *"workflows/release.yml/runs"*)
        for wanted in --paginate --slurp "-X GET" "head_sha=$(cat "$GH_STATE/sha")" branch=develop \
            event=workflow_dispatch per_page=100; do
            [[ " $* " == *" $wanted "* ]] || { echo "The listing lacks $wanted" >&2; exit 2; }
        done
        printf '[%s]\n' "$(cat "$GH_STATE/runs.json")"
        ;;
    *"workflows/release.yml/dispatches"*)
        echo dispatched >> "$GH_STATE/dispatches"
        echo '{"workflow_run_id": 7}'
        ;;
    *"/releases/tags/"*)
        [[ -f "$GH_STATE/release" ]] || not_found
        jq -r "$filter" "$GH_STATE/release"
        ;;
    "run rerun "*)
        echo "$*" >> "$GH_STATE/reruns"
        ;;
    "run watch "*)
        if take lost; then
            echo "failed to get run: HTTP 404: Not Found" >&2
            exit 1
        fi
        cp "$GH_STATE/outcome" "$GH_STATE/over"
        [[ "$(cat "$GH_STATE/says")" == success ]]
        ;;
    *"/actions/runs/"*)
        if [[ -n "$silent" ]]; then
            ! take unread || not_found
        else
            ! take blind || not_found
        fi
        attempt=1
        if [[ -s "$GH_STATE/reruns" ]]; then
            if take stale; then
                jq -r "$filter" <<<'{"run_attempt": 1, "status": "completed", "conclusion": "failure"}'
                exit 0
            fi
            attempt=2
        fi
        if [[ -f "$GH_STATE/over" ]]; then
            run="{\"run_attempt\": $attempt, \"status\": \"completed\", \"conclusion\": \"$(cat "$GH_STATE/over")\"}"
        else
            run="{\"run_attempt\": $attempt, \"status\": \"in_progress\", \"conclusion\": null}"
        fi
        [[ -n "$silent" ]] || jq -r "$filter" <<<"$run"
        ;;
    *) echo "Unexpected gh call: $*" >&2; exit 2 ;;
esac
STUB
chmod +x "$temp/bin/git" "$temp/bin/sleep" "$temp/bin/gh"

# release CASE RUNS UNREAD LOST BLIND OUTCOME [SAYS] [TAG] [PUBLISHER] [PUBLISHED_SHA]
# [STALE]: run the command in a fresh fixture.
release() {
    local name=$1 listed=$2 unread=$3 lost=$4 blind=$5 outcome=$6 says=${7:-$6} tag=${8:-} publisher=${9:-}
    local published=${10:-} stale=${11:-0}
    repo="$temp/$name"
    export GH_STATE="$temp/$name.state"
    mkdir "$GH_STATE"
    "$real_git" init -q --bare "$repo.origin"
    "$real_git" init -q -b develop "$repo"
    cd "$repo"
    mkdir -p .github/scripts
    cp "$root/.github/scripts/release-develop.sh" .github/scripts/
    printf '#!/bin/sh\necho "CI OK passed for $2."\n' > .github/scripts/ci-ok-status.sh
    "$real_git" add .
    "$real_git" -c user.name=Test -c user.email=test@example.org commit -qm initial --no-gpg-sign
    "$real_git" remote add origin "$repo.origin"
    "$real_git" push -q origin develop
    sha=$("$real_git" rev-parse HEAD)
    [[ -z "$tag" ]] || "$real_git" push -q origin "HEAD:refs/tags/$tag"
    [[ -z "$publisher" ]] ||
        printf '{"body": "Notes.\\n\\n<!-- Release run %s at %s -->"}\n' "$publisher" "${published:-$sha}" > "$GH_STATE/release"
    echo "$sha" > "$GH_STATE/sha"
    echo "$blind" > "$GH_STATE/blind"
    echo "$says" > "$GH_STATE/says"
    printf '%s\n' "${listed//SHA/$sha}" > "$GH_STATE/runs.json"
    echo "$unread" > "$GH_STATE/unread"
    echo "$lost" > "$GH_STATE/lost"
    echo "$outcome" > "$GH_STATE/outcome"
    echo "$stale" > "$GH_STATE/stale"
    : > "$GH_STATE/dispatches"
    : > "$GH_STATE/reruns"
    log="$temp/$name.log"
    status=0
    PATH="$temp/bin:$PATH" bash .github/scripts/release-develop.sh >"$log" 2>&1 || status=$?
    dispatches=$(grep -c . "$GH_STATE/dispatches" || true)
    watches=$(grep -c '^run watch ' "$GH_STATE/calls" || true)
    main=$("$real_git" -C "$repo.origin" rev-parse --verify -q refs/heads/main || true)
}
# expect WHAT STATUS DISPATCHES WATCHES MAIN(moved|kept)
expect() {
    local moved=kept
    [[ "$main" != "$sha" ]] || moved=moved
    if [[ "$status" != "$2" || "$dispatches" != "$3" || "$watches" != "$4" || "$moved" != "$5" ]]; then
        cat "$log" >&2
        echo "$1: status $status, $dispatches dispatch(es), $watches watch(es), main $moved" >&2
        echo "Expected status $2, $3 dispatch(es), $4 watch(es), main $5" >&2
        exit 1
    fi
    echo "Passed: $1"
}
none='{"workflow_runs": []}'
run() { printf '{"workflow_runs": [%s]}' "$1"; }
# entry ID SHA STATUS CONCLUSION [BRANCH]
entry() {
    printf '{"id": %s, "head_sha": "%s", "status": "%s", "conclusion": %s, "head_branch": "%s", "run_attempt": 1}' \
        "$1" "$2" "$3" "$4" "${5:-develop}"
}
other=0000000000000000000000000000000000000000

release plain "$none" 0 0 0 success
expect "a release is dispatched once, followed, and main is moved" 0 1 1 moved

release unread "$none" 3 2 0 success
expect "a run that cannot be read yet is waited for and watched again" 0 1 3 moved

release blind "$none" 0 1 5 success
expect "a state that cannot be read is asked for again" 0 1 6 moved

release failed "$none" 0 1 0 failure
expect "a run that fails leaves main where it was" 1 1 2 kept

release misreported "$none" 0 0 0 failure success
expect "a watch that reports success does not stand in for the run's conclusion" 1 1 1 kept

release lost "$none" 0 1000 1000 success
expect "a run that can no longer be read leaves main where it was" 1 1 30 kept
grep -q "Run just release again" "$log"

release going "$(run "$(entry 9 SHA queued null), $(entry 5 SHA in_progress null), $(entry 3 SHA completed '"failure"')")" 0 0 0 success
expect "a run under way for the commit is followed, not dispatched again" 0 0 1 moved
grep -q "^run watch 5 " "$GH_STATE/calls"

release over "$(run "$(entry 4 SHA completed '"failure"'), $(entry 6 SHA completed '"success"'), $(entry 8 SHA queued null)")" 0 0 0 failure
expect "a run that already succeeded only moves main" 0 0 0 moved

release other "$(run "$(entry 4 SHA completed '"cancelled"'), $(entry 6 $other completed '"success"'), $(entry 8 SHA completed '"success"' sandbox), $(entry 9 SHA queued null sandbox)")" 0 0 0 success
expect "a failure, another commit and another branch do not stand in for this release" 0 1 1 moved

release retry "$(run "$(entry 6 SHA completed '"failure"'), $(entry 4 SHA completed '"failure"')")" \
    0 0 0 success success "" "" "" 2
expect "an untagged failure retries the original run and waits for its new attempt" 0 0 3 moved
[[ "$(cat "$GH_STATE/reruns")" == "run rerun 4 --repo github.com/example/fixture --failed" ]]

release retry_fails "$(run "$(entry 4 SHA completed '"failure"')")" 0 0 0 failure
expect "a failed retry stops after one attempt and keeps main" 1 0 1 kept
[[ "$(wc -l < "$GH_STATE/reruns")" -eq 1 ]]

release published "$(run "$(entry 4 SHA completed '"failure"'), $(entry 6 SHA completed '"failure"')")" \
    0 0 0 success success v1.2.3 6
expect "a published release resumes the run that owns it" 0 0 1 moved
[[ "$(cat "$GH_STATE/reruns")" == "run rerun 6 --repo github.com/example/fixture --failed" ]]

release unnamed "$(run "$(entry 4 SHA completed '"failure"')")" 0 0 0 success success v1.2.3
expect "a published release that names no run is not dispatched again either" 1 0 0 kept
[[ ! -s "$GH_STATE/reruns" ]]

release elsewhere "$(run "$(entry 4 SHA completed '"failure"')")" 0 0 0 success success v1.2.3 22 "$other"
expect "a release that names a run of another commit is not taken at its word" 1 0 0 kept
[[ ! -s "$GH_STATE/reruns" ]]

release unlisted_publisher "$(run "$(entry 4 SHA completed '"failure"'), $(entry 6 $other completed '"failure"')")" \
    0 0 0 success success v1.2.3 6
expect "the publishing run must be listed for the same develop commit" 1 0 0 kept
[[ ! -s "$GH_STATE/reruns" ]]

release marked "$none" 0 0 0 success success milestone
expect "a tag that is not a version does not stand in for a release" 0 1 1 moved

release padded "$none" 0 0 0 success success v01.2.3
expect "a tag that only looks like a version does not stand in for one" 0 1 1 moved

release partial '{"total_count": 3, "workflow_runs": []}' 0 0 0 success
expect "a list of runs that is not whole dispatches nothing" 1 0 0 kept
