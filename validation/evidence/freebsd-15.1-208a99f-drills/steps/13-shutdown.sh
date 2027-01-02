# Stopping the manager leaves services running; halting them leaves nothing.
. "$HOME/drills/lib.sh"
before=$(pids)
manager stop; if manager_running; then exit 1; fi
sleep 4; test "$(pids)" = "$before"; echo "services survived the manager stop"
ctl halt --all; nothing_running
for s in api worker; do sudo tail -n 1 $APPLOG/$s.log | grep stopped-cleanly; done
size=$(sudo cat $APPLOG/api.log | wc -l); sleep 4; test "$(sudo cat $APPLOG/api.log | wc -l)" = "$size"
manager start; both_ready 60; snapshot
