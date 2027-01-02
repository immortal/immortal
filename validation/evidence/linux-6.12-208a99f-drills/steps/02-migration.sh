# INSTALL.md "Definition migration": unversioned definitions are refused, their
# converted form is accepted and planned, and the old logging keys are converted.
. "$HOME/drills/lib.sh"
chmod 0755 "$KIT/defs" "$KIT/defs/alias" "$KIT/defs/legacy" "$KIT/defs/v2"; chmod 0644 "$KIT"/defs/*/*.yml
for f in "$KIT"/defs/legacy/*.yml; do
    cat "$f"
    if "$CAND_DIR/immortal" --config "$f" --check-config; then echo "UNEXPECTED: accepted"; exit 1; fi
done
for f in "$KIT"/defs/v2/*.yml; do cat "$f"; "$CAND_DIR/immortal" --config "$f" --check-config; done
plan=$("$CAND_DIR/immortaldir" --once --dry-run "$KIT/defs/v2")
test "$plan" = "$(printf 'START\tapi\nSTART\tworker')"
got=$("$CAND_DIR/immortal" --config "$KIT/defs/alias/api.yml" --check-config | awk '/^log:/ { on = 1; print; next } on && /^[^ ]/ { exit } on { print }')
want=$(printf '%s\n' 'log:' '  stdout:' '    file: /var/log/api.log' '    age: 1d' '    keep: 7' '    size: 1MiB' '  stderr:' '    file: /var/log/api.err')
printf '%s\n' "$got"; test "$got" = "$want"
test ! -e "$HOME/.immortal"
