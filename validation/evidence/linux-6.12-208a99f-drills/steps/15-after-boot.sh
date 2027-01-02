# The restart must have let every service stop by itself, and the boot must bring
# them back without help.
. "$HOME/drills/lib.sh"
if [ $OS = Linux ]; then id=$(cat /proc/sys/kernel/random/boot_id); else id=$(sysctl -n kern.boottime); fi
test "$id" != "$(sudo cat $STATE/boot.before)"
uptime
both_ready 120; manager_running; sleep 3; supervisors_run "$CAND_DIR"; snapshot
asked=$(sudo cat $STATE/reboot.requested)
for s in api worker; do
    echo "-- $s from the restart request on, repeated beats left out"
    sudo awk -v t="$asked" '$2 >= t { if ($3 != "beat" || last != "beat") print; last = $3 }' $APPLOG/$s.log
    # The last line before the start after the boot must be the service ending
    # on request, not a beat that a sudden end cut off.
    end=$(sudo awk '$3 == "started" { before = last } { last = $2 " " $3 } END { print before }' $APPLOG/$s.log)
    echo "last line before the restart: $end"
    test "${end#* }" = stopped-cleanly
    # It must belong to this restart, not to an earlier halt.
    test "$(printf '%s\n' "$asked" "${end% *}" | sort | head -n 1)" = "$asked"
done
echo "both services stopped in order at shutdown"
if [ $OS = Linux ]; then
    sudo journalctl -b -1 --no-pager -o short-iso -u immortaldir -u immortal-halt -n 20
    if sudo journalctl -b -1 --no-pager -o cat -u immortal-halt | grep -iE 'failed|timed out'; then exit 1; fi
fi
