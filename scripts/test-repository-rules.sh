#!/usr/bin/env bash
# Exercise the repository rules helper against a stand-in for GitHub.
set -euo pipefail
root=$(git rev-parse --show-toplevel)
temp=$(mktemp -d)
trap 'rm -rf -- "$temp"' EXIT
mkdir "$temp/bin"
# State under $GH_STATE: live.json (rulesets), protection (older rules, when any).
cat > "$temp/bin/gh" <<'STUB'
#!/usr/bin/env bash
set -euo pipefail
echo "$*" >> "$GH_STATE/calls"
live="$GH_STATE/live.json"
store() { jq "$@" "$live" > "$live.new"; mv "$live.new" "$live"; }
case "$*" in
    "api --paginate --slurp "*"/rulesets?"*) jq '[map({id, name})]' "$live" ;;
    "api -X POST "*"/rulesets --input -")
        [[ ! -f "$GH_STATE/refuse" ]] || { echo "gh: Forbidden (HTTP 403)" >&2; exit 1; }
        store --argjson new "$(cat)" '. + [$new + {id: (length + 1), created_at: "now"}]'
        ;;
    "api -X PUT "*"/rulesets/"*) store --argjson new "$(cat)" --argjson id "${4##*/}" 'map(if .id == $id then $new + {id: $id} else . end)' ;;
    "api -X DELETE "*"/branches/develop/protection") rm "$GH_STATE/protection" ;;
    "api "*"/rulesets/"*) jq -e --argjson id "${2##*/}" '.[] | select(.id == $id)' "$live" ;;
    "api "*"/branches/develop/protection")
        [[ ! -f "$GH_STATE/outage" ]] || { echo "gh: Bad Gateway (HTTP 502)" >&2; exit 1; }
        [[ -f "$GH_STATE/protection" ]] || { echo "gh: Branch not protected (HTTP 404)" >&2; exit 1; }
        cat "$GH_STATE/protection"
        ;;
    *) echo "Unexpected gh call: $*" >&2; exit 2 ;;
esac
STUB
chmod +x "$temp/bin/gh"

fixture() {
    export GH_STATE="$temp/$1.state"
    mkdir -p "$GH_STATE" "$temp/$1/.github"
    git init -q "$temp/$1"
    cp "$root/.github/rulesets.json" "$temp/$1/.github/"
    echo '[]' > "$GH_STATE/live.json"
    cd "$temp/$1"
}
# rules MODE STATUS WHAT
rules() {
    local status=0
    PATH="$temp/bin:$PATH" bash "$root/.github/scripts/repository-rules.sh" "$1" example/fixture > "$temp/log" 2>&1 || status=$?
    if [[ "$status" != "$2" ]]; then
        cat "$temp/log" >&2
        echo "$3: status $status, expected $2" >&2
        exit 1
    fi
    echo "Passed: $3"
}

fixture fresh
echo '{"old": true}' > "$GH_STATE/protection"
rules check 1 "missing rules and older protection are reported"
if grep -qE -- '-X (POST|PUT|DELETE)' "$GH_STATE/calls"; then echo "check wrote to GitHub" >&2; exit 1; fi
rules apply 0 "the rules are created and the older protection is replaced"
[[ ! -f "$GH_STATE/protection" && "$(cat .git/develop-protection-*.json)" == '{"old": true}' ]]
rules check 0 "applied rules match"
rules apply 0 "applying again changes nothing"
[[ "$(jq length "$GH_STATE/live.json")" == 3 ]]
jq 'map(del(.conditions.ref_name.exclude))' "$GH_STATE/live.json" > sparse && mv sparse "$GH_STATE/live.json"
rules check 0 "an empty list GitHub leaves out still matches"
jq 'map(.conditions.ref_name.exclude = ["refs/heads/develop"])' "$GH_STATE/live.json" > drift && mv drift "$GH_STATE/live.json"
rules check 1 "a branch excluded on GitHub is reported"
rules apply 0 "the exclusion is removed"
jq 'map(.enforcement = "disabled")' "$GH_STATE/live.json" > drift && mv drift "$GH_STATE/live.json"
rules check 1 "a rule switched off on GitHub is reported"
rules apply 0 "a changed rule is put back"
jq '. + [.[0] + {id: 9, name: "By hand"}]' "$GH_STATE/live.json" > extra && mv extra "$GH_STATE/live.json"
rules check 1 "a rule the file does not have is reported"

fixture refused
touch "$GH_STATE/refuse"
echo '{"old": true}' > "$GH_STATE/protection"
rules apply 1 "a refused change keeps the older protection"
[[ -f "$GH_STATE/protection" ]]

fixture outage
touch "$GH_STATE/outage"
rules apply 1 "an unreadable protection stops before any change"
[[ "$(cat "$GH_STATE/live.json")" == '[]' ]]
