# Install 912d90e as INSTALL.md describes, with its shutdown companion.
. "$HOME/drills/lib.sh"
install_release "$PREV_DIR" "$PREV"
sudo install -d -m 0755 /usr/local/lib; sudo cp -R "$PREV_DIR" "$ROLLBACK"
sudo install -d -m 0755 "$DEFS"
sudo install -m 0644 "$KIT/defs/v2/api.yml" "$KIT/defs/v2/worker.yml" "$DEFS/"
install_init "$PREV_DIR"
enable_manager
both_ready 60; sleep 4; supervisors_run "$PREV_DIR"; snapshot
