# First replace the programs and restart only the manager: running services must
# not notice. Then halt everything and start again on the candidate.
. "$HOME/drills/lib.sh"
before=$(pids)
install_release "$CAND_DIR" "$CAND"
install_init "$CAND_DIR"
manager restart; sleep 3; manager_running
test "$(pids)" = "$before"; echo "the manager restart kept every supervisor and service"
snapshot
ctl restart worker; wait_state worker ready 30
test "$(pids)" != "$before"; echo "the new client controls the old supervisors"
manager stop; ctl halt --all; nothing_running
manager start; both_ready 60; sleep 4
supervisors_run "$CAND_DIR"; snapshot
