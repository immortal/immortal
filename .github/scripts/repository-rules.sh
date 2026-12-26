#!/usr/bin/env bash
# Compare GitHub's branch and tag rules with .github/rulesets.json, or apply them.
#
# Usage: repository-rules.sh check|apply [OWNER/REPO]
#
# check only reads. apply creates or updates the rulesets in the file, confirms
# them, and only then removes the older branch protection from develop, after
# saving a copy in the Git directory. It never touches master, and it leaves
# rulesets it does not know for a person to decide on.
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"

mode=${1:-}
repo=${2:-immortal/immortal}
[[ "$mode" == check || "$mode" == apply ]] ||
    { echo "Usage: repository-rules.sh check|apply [OWNER/REPO]" >&2; exit 2; }
wanted="$(jq -ce . .github/rulesets.json)"
rulesets="repos/$repo/rulesets"
legacy="repos/$repo/branches/develop/protection"

# Keep only what the file can declare, in a stable order: GitHub adds ids,
# dates, and new optional parameters of its own, and may leave out empty lists.
normalize='
    {name, target, enforcement, bypass_actors: (.bypass_actors // "hidden"),
     include: ((.conditions.ref_name.include // []) | sort),
     exclude: ((.conditions.ref_name.exclude // []) | sort),
     rules: ([.rules[] | {type} + (if .type == "required_status_checks" then {parameters: (.parameters |
        {strict_required_status_checks_policy,
         do_not_enforce_on_create: (.do_not_enforce_on_create // false),
         required_status_checks: ([.required_status_checks[] | {context, integration_id}] | sort_by(.context))})}
        else {} end)] | sort_by(.type))}'

listed='' live='' protection=''
load() {
    local ids id one
    listed="$(gh api --paginate --slurp "$rulesets?includes_parents=false&per_page=100" | jq -c 'add // []')"
    ids="$(jq -r '.[].id' <<<"$listed")"
    live='[]'
    for id in $ids; do
        one="$(gh api "$rulesets/$id")"
        live="$(jq -c --argjson one "$one" '. + [$one]' <<<"$live")"
    done
    # Only a definite 404 means there is no older protection.
    if ! protection="$(gh api "$legacy" 2>&1)"; then
        [[ "$protection" == *"HTTP 404"* ]] ||
            { echo "Cannot read the protection of develop: $protection" >&2; exit 1; }
        protection=''
    fi
}
rules_differ() {
    diff -u --label rulesets.json --label GitHub \
        <(jq -S "map($normalize) | sort_by(.name)" <<<"$wanted") \
        <(jq -S "map($normalize) | sort_by(.name)" <<<"$live")
}

load
if [[ "$mode" == apply ]]; then
    count="$(jq length <<<"$wanted")"
    for ((i = 0; i < count; i++)); do
        ruleset="$(jq -c ".[$i]" <<<"$wanted")"
        name="$(jq -r .name <<<"$ruleset")"
        id="$(jq -r --arg name "$name" '[.[] | select(.name == $name)] |
            if length > 1 then error("Several rulesets are named " + $name) else .[0].id // "" end' <<<"$listed")"
        if [[ -n "$id" ]]; then
            gh api -X PUT "$rulesets/$id" --input - <<<"$ruleset" >/dev/null
            echo "Updated: $name"
        else
            gh api -X POST "$rulesets" --input - <<<"$ruleset" >/dev/null
            echo "Created: $name"
        fi
    done
    load
    rules_differ || { echo "GitHub does not hold the declared rules. The older protection was kept." >&2; exit 1; }
    if [[ -n "$protection" ]]; then
        backup="$(git rev-parse --absolute-git-dir)/develop-protection-$(date -u +%Y%m%dT%H%M%SZ).json"
        printf '%s\n' "$protection" >"$backup"
        gh api -X DELETE "$legacy"
        echo "Removed the older protection of develop. Copy: $backup"
        load
    fi
fi

status=0
rules_differ || status=1
if [[ -n "$protection" ]]; then
    echo "develop still has its older branch protection."
    status=1
fi
if [[ "$status" == 0 ]]; then
    echo "GitHub matches .github/rulesets.json."
else
    echo "GitHub does not match .github/rulesets.json." >&2
fi
exit "$status"
