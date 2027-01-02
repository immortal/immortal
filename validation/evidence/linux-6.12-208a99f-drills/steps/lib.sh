# Shared helpers for the release drills on Linux and FreeBSD.
PREV=912d90e482cd280f76e520e17f31595b0c19df6b
CAND=208a99f7332d734d12f189c5f5af7fe945360fd8
KIT=$HOME/drills
OS=$(uname -s)
STATE=/var/db/drill-app
APPLOG=/var/log/drill-app
ROLLBACK=/usr/local/lib/drill-rollback
PREV_DIR=$KIT/previous
BINS="/usr/local/sbin/immortal /usr/local/sbin/immortaldir /usr/local/bin/immortalctl /usr/local/sbin/immortallog"
case $OS in
    Linux) DEFS=/etc/immortal RUN=/run/immortal TARGET=x86_64-unknown-linux-gnu ;;
    FreeBSD) DEFS=/usr/local/etc/immortal RUN=/var/run/immortal TARGET=x86_64-unknown-freebsd ;;
    *) echo "unsupported system $OS"; exit 1 ;;
esac
CAND_DIR=$KIT/unpacked/immortal-0.25.0-$TARGET
hash_of() { sudo sha256sum "$1" | cut -d ' ' -f 1; }
ctl() { sudo /usr/local/bin/immortalctl "$@"; }
state_of() { ctl status --no-header 2>/dev/null | awk -v s="$1" '$2 == s { print $8 }'; }
pids() { ctl status --no-header | awk '{ print $2, $4, $5 }' | sort; }
wait_state() { # SERVICE STATE SECONDS
    waited=0
    while [ "$(state_of "$1")" != "$2" ]; do
        waited=$((waited + 1))
        [ "$waited" -le "$3" ] || { echo "TIMEOUT: $1 not $2 after $3s"; ctl status; return 1; }
        sleep 1
    done
    echo "$1 is $2 after ${waited}s"
}
both_ready() { wait_state api ready "$1"; wait_state worker ready "$1"; }
install_release() { # DIR REVISION
    for b in immortal immortaldir immortallog; do sudo install -m 0755 "$1/$b" "/usr/local/sbin/$b"; done
    sudo install -m 0755 "$1/immortalctl" /usr/local/bin/immortalctl
    for b in $BINS; do
        "$b" --version
        [ "$("$b" --version | sed 's/.* - //')" = "$2" ] || { echo "WRONG revision: $b"; return 1; }
    done
}
install_init() { # DIR
    case $OS in
        Linux)
            sudo install -m 0644 "$1/contrib/systemd/immortaldir.service" "$1/contrib/systemd/immortal-halt.service" /etc/systemd/system/
            sudo systemctl daemon-reload ;;
        FreeBSD)
            sudo install -d -m 0755 /usr/local/etc/rc.d
            sudo install -o root -g wheel -m 0555 "$1/contrib/freebsd/immortaldir" "$1/contrib/freebsd/immortal_halt" /usr/local/etc/rc.d/ ;;
    esac
}
enable_manager() {
    case $OS in
        Linux) sudo systemctl enable --now immortal-halt immortaldir ;;
        FreeBSD)
            sudo sysrc immortaldir_enable=YES immortal_halt_enable=YES
            sudo service immortal_halt start; sudo service immortaldir start ;;
    esac
}
manager() { # start|stop|restart
    case $OS in
        Linux) sudo systemctl "$1" immortaldir ;;
        FreeBSD) sudo service immortaldir "$1" ;;
    esac
}
manager_running() { pgrep -x immortaldir >/dev/null; }
exe_hash() { # PID: hash of the program a process runs
    case $OS in
        Linux) hash_of "/proc/$1/exe" ;;
        # The kernel names the image only while the installed file is unchanged.
        FreeBSD) hash_of "$(sudo procstat -h binary "$1" | awk '{ print $4 }')" ;;
    esac
}
supervisors_run() { # DIR: every supervisor runs this build
    want=$(hash_of "$1/immortal"); seen=0
    for pid in $(ctl status --no-header | awk '{ print $4 }'); do
        [ "$(exe_hash "$pid")" = "$want" ] || { echo "supervisor $pid runs another program"; return 1; }
        seen=$((seen + 1))
    done
    [ "$seen" -eq 2 ] || { echo "expected two supervisors, saw $seen"; return 1; }
    echo "both supervisors run $want"
}
nothing_running() {
    sleep 1
    for p in immortal immortaldir immortallog; do
        if pgrep -x "$p"; then echo "LEFTOVER process $p"; return 1; fi
    done
    if pgrep -f 'libexec/drill-app/heartbeat'; then echo "LEFTOVER service"; return 1; fi
    if sudo find "$RUN" -type s 2>/dev/null | grep .; then echo "LEFTOVER socket"; return 1; fi
    echo "no supervisor, manager, service, log adapter, or socket remains"
}
remove_inactive_runtime() {
    sudo find "$RUN" -mindepth 1 | sort
    for s in api worker; do
        [ -z "$(sudo find "$RUN/$s" -type s)" ] || { echo "ACTIVE socket for $s"; return 1; }
        # The lock must be free, so no supervisor can still own the entry.
        case $OS in
            Linux) sudo flock -n "$RUN/$s/supervisor.lock" true ;;
            FreeBSD) sudo lockf -k -t 0 "$RUN/$s/supervisor.lock" true ;;
        esac || { echo "LOCKED: $s"; return 1; }
        echo "$RUN/$s: no socket, lock free"
        sudo rm "${RUN:?}/${s:?}/supervisor.lock"
        sudo rmdir "${RUN:?}/${s:?}"
    done
    sudo find "${RUN:?}/.definitions" -mindepth 1 -maxdepth 1 -type f -delete
    sudo rmdir "${RUN:?}/.definitions"
}
snapshot() {
    echo "-- processes"; ps -axo pid,ppid,pgid,user,etime,args | awk 'NR == 1 || /sbin\/immortal|drill-app\/heartbeat/' | grep -v awk
    echo "-- runtime root"; sudo find "$RUN" -mindepth 1 -maxdepth 2 | sort
    echo "-- status"; ctl status
    echo "-- last lines"; sudo tail -n 1 $APPLOG/api.log $APPLOG/worker.log
}
