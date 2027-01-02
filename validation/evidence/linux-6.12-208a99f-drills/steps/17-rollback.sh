# INSTALL.md "Rollback": stop the manager, halt, clear inactive runtime entries,
# restore the previous programs and start files, and start again.
. "$HOME/drills/lib.sh"
manager stop; ctl halt --all; nothing_running
sha256sum "$DEFS"/*.yml "$KIT"/defs/v2/*.yml
remove_inactive_runtime
install_release "$ROLLBACK" "$PREV"
install_init "$ROLLBACK"
manager start; both_ready 60; sleep 4; supervisors_run "$ROLLBACK"; snapshot
