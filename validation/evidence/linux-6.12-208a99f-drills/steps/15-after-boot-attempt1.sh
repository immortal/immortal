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
    # The first line that is not a beat must be the service ending on request.
    first=$(sudo awk -v t="$asked" '$2 >= t && $3 != "beat" { print $3; exit }' $APPLOG/$s.log)
    test "$first" = stopped-cleanly
done
echo "both services stopped in order at shutdown"
if [ $OS = Linux ]; then
    sudo journalctl -b -1 --no-pager -o short-iso -u immortaldir -u immortal-halt -n 20
    if sudo journalctl -b -1 --no-pager -o cat -u immortal-halt | grep -iE 'failed|timed out'; then exit 1; fi
fi
