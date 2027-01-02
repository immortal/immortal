# A definition that cannot run must not start, nor must the service that needs it.
. "$HOME/drills/lib.sh"
work=$(mktemp -d "$KIT/inv.XXXXXX"); mkdir -m 0755 "$work/defs"; mkdir -m 0700 "$work/run"
sed "s#$STATE/api#$STATE/missing#" "$KIT/defs/v2/api.yml" > "$work/defs/api.yml"
sed "s#$APPLOG/worker.log#$work/worker.log#" "$KIT/defs/v2/worker.yml" > "$work/defs/worker.yml"
chmod 0644 "$work"/defs/*.yml
if "$CAND_DIR/immortaldir" --once --dry-run "$work/defs"; then dry=0; else dry=$?; fi
if "$CAND_DIR/immortaldir" --once --runtime-dir "$work/run" --supervisor-binary "$CAND_DIR/immortal" "$work/defs"; then real=0; else real=$?; fi
echo "dry-run exit=$dry, one-shot exit=$real"
test "$dry" -ne 0; test "$real" -ne 0
test -z "$(find "$work/run" -type s)"
nothing_running
