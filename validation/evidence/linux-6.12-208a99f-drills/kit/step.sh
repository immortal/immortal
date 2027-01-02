#!/bin/sh
# Record one drill step: its commands, output, and exit status.
K=$HOME/drills; D=$HOME/immortal-evidence/drills-208a99f; mkdir -p "$D/steps"
cp "$K/steps/$1.sh" "$D/steps/"; cp "$K/lib.sh" "$D/steps/"
{
    echo "# step: $1"; echo "# host: $(uname -srm)"; echo "# start: $(date -u +%FT%TZ)"
    sh -ex "$K/steps/$1.sh" 2>&1; status=$?
    echo "# exit: $status $(date -u +%FT%TZ)"
} > "$D/$1.log"
tail -n 1 "$D/$1.log"; grep -q '^# exit: 0 ' "$D/$1.log"
