# Remove exactly what the drills installed and prove nothing is left.
. "$HOME/drills/lib.sh"
E=$HOME/immortal-evidence/drills-208a99f/service-logs; mkdir -p "$E"
manager stop
case $OS in
    Linux) sudo systemctl stop immortal-halt; sudo systemctl disable immortaldir immortal-halt ;;
    FreeBSD) sudo service immortal_halt stop ;;
esac
nothing_running
for s in api worker; do sudo cat $APPLOG/$s.log > "$E/$s.log"; done
case $OS in
    Linux)
        sudo rm /etc/systemd/system/immortaldir.service /etc/systemd/system/immortal-halt.service
        sudo systemctl daemon-reload ;;
    FreeBSD)
        test ! -e /var/run/immortaldir.pid
        sudo sysrc -x immortaldir_enable immortal_halt_enable
        sudo rm /usr/local/etc/rc.d/immortaldir /usr/local/etc/rc.d/immortal_halt ;;
esac
remove_inactive_runtime
sudo rmdir "${RUN:?}"
sudo rm "${DEFS:?}/api.yml" "${DEFS:?}/worker.yml"
sudo rmdir "${DEFS:?}"
sudo rm /usr/local/sbin/immortal /usr/local/sbin/immortaldir /usr/local/sbin/immortallog /usr/local/bin/immortalctl
sudo rm -r /usr/local/lib/drill-rollback /usr/local/libexec/drill-app /var/db/drill-app /var/log/drill-app
for p in "$DEFS" "$RUN" $BINS $ROLLBACK $STATE $APPLOG /usr/local/libexec/drill-app /etc/systemd/system/immortaldir.service /etc/systemd/system/immortal-halt.service /usr/local/etc/rc.d/immortaldir /usr/local/etc/rc.d/immortal_halt; do test ! -e "$p"; done
if [ $OS = FreeBSD ] && sysrc -a | grep '^immortal'; then exit 1; fi
echo "host restored: nothing of Immortal's or the drills' is left"
