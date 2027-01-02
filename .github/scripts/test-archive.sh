#!/bin/sh
# Install a release archive on a disposable host, run a service through the
# platform's own init system, upgrade in place, and remove everything again.
#
# Usage: IMMORTAL_DISPOSABLE_HOST=yes test-archive.sh ARCHIVE VERSION COMMIT
#
# Follows INSTALL.md and must run as root. It writes to system directories, so it
# refuses a host that is not declared disposable or already has Immortal on it.
set -eu

archive=${1:?Expected a release archive}
version=${2:?Expected the version}
commit=${3:?Expected the full commit SHA}
service=smoke
[ "${IMMORTAL_DISPOSABLE_HOST:-}" = yes ] ||
    { echo "Set IMMORTAL_DISPOSABLE_HOST=yes on a host you can throw away." >&2; exit 2; }
[ "$(id -u)" = 0 ] || { echo "Run as root." >&2; exit 2; }
umask 022

sbin=/usr/local/sbin
bin=/usr/local/bin
platform=$(uname -s)
case "$platform" in
    Linux) definitions=/etc/immortal runtime=/run/immortal ;;
    FreeBSD) definitions=/usr/local/etc/immortal runtime=/var/run/immortal ;;
    Darwin) definitions=/usr/local/etc/immortal runtime=/private/var/db/immortal/run ;;
    *) echo "Unsupported platform $platform." >&2; exit 2 ;;
esac
for path in "$sbin/immortal" "$sbin/immortaldir" "$sbin/immortallog" "$bin/immortalctl" "$definitions" "$runtime"; do
    [ ! -e "$path" ] || { echo "$path already exists; this host is not clean." >&2; exit 2; }
done

work=$(mktemp -d /var/tmp/immortal-archive.XXXXXX)
log=$work/service.log
control() { "$bin/immortalctl" --runtime-dir "$runtime" "$@"; }
step() { echo "== $*"; }
fail() {
    echo "::error::$*" >&2
    control -o json status >&2 || true
    case "$platform" in
        Linux) journalctl --no-pager -n 50 -u immortaldir -u immortal-halt >&2 || true ;;
        FreeBSD) tail -n 50 /var/log/daemon.log /var/log/messages >&2 || true ;;
        Darwin) tail -n 50 /var/log/immortaldir.err.log >&2 || true ;;
    esac
    exit 1
}
# main_pid: print the service's PID once it is ready, or fail within 30 seconds.
main_pid() {
    tries=0
    while [ "$tries" -lt 60 ]; do
        status=$(control -o json status "$service" 2>/dev/null || true)
        case "$status" in
            *'"state":"ready"'*)
                printf '%s\n' "$status" | sed -n 's/.*"main_pid":\([0-9][0-9]*\).*/\1/p'
                return 0
                ;;
        esac
        tries=$((tries + 1))
        sleep 0.5
    done
    return 1
}
# gone PID WHAT: the process must disappear within 30 seconds.
gone() {
    # Without a PID the loop below would pass without looking at anything.
    case "$1" in
        '' | 0* | *[!0-9]*) fail "$2 has no usable PID to check (got '$1')." ;;
    esac
    tries=0
    while kill -0 "$1" 2>/dev/null; do
        tries=$((tries + 1))
        [ "$tries" -lt 60 ] || fail "$2 (PID $1) is still running."
        sleep 0.5
    done
}
install_binaries() {
    install -d -m 0755 "$sbin" "$bin"
    for binary in immortal immortaldir immortallog; do
        install -m 0755 "$release/$binary" "$sbin/$binary"
    done
    install -m 0755 "$release/immortalctl" "$bin/immortalctl"
    for binary in "$sbin/immortal" "$sbin/immortaldir" "$sbin/immortallog" "$bin/immortalctl"; do
        reported=$("$binary" --version)
        [ "$reported" = "${binary##*/} $version - $commit" ] || fail "$binary reports '$reported'."
    done
}
install_init_files() {
    case "$platform" in
        Linux)
            install -m 0644 "$release"/contrib/systemd/*.service /etc/systemd/system/
            systemctl daemon-reload
            ;;
        FreeBSD)
            install -d -m 0755 /usr/local/etc/rc.d
            install -m 0755 "$release/contrib/freebsd/immortaldir" "$release/contrib/freebsd/immortal_halt" \
                /usr/local/etc/rc.d/
            sysrc immortaldir_enable=YES immortal_halt_enable=YES
            ;;
        Darwin)
            install -d -m 0755 "${runtime%/*}" "$runtime"
            install -m 0644 "$release/contrib/launchd/run.immortal.immortaldir.plist" /Library/LaunchDaemons/
            ;;
    esac
}
start_manager() {
    case "$platform" in
        Linux) systemctl enable --now immortal-halt immortaldir ;;
        FreeBSD) service immortal_halt start && service immortaldir start ;;
        Darwin) launchctl bootstrap system /Library/LaunchDaemons/run.immortal.immortaldir.plist ;;
    esac
}
stop_manager() {
    case "$platform" in
        Linux) systemctl stop immortaldir ;;
        FreeBSD) service immortaldir stop ;;
        Darwin)
            # bootout may return before the job is gone, and bootstrap then fails.
            launchctl bootout system/run.immortal.immortaldir || true
            tries=0
            while launchctl print system/run.immortal.immortaldir >/dev/null 2>&1; do
                tries=$((tries + 1))
                [ "$tries" -lt 60 ] || fail "launchd did not remove the manager."
                sleep 0.5
            done
            ;;
    esac
}
# Halt every service the way a shutdown does; launchd has no such hook.
halt_services() {
    case "$platform" in
        Linux) systemctl stop immortal-halt && ! systemctl is-failed --quiet immortal-halt ;;
        FreeBSD) service immortal_halt stop ;;
        Darwin) control halt --all ;;
    esac
}

# Remove what the installation below adds.
remove_files() {
    case "$platform" in
        Linux)
            systemctl disable immortaldir immortal-halt
            rm -f /etc/systemd/system/immortaldir.service /etc/systemd/system/immortal-halt.service
            systemctl daemon-reload
            ;;
        FreeBSD)
            sysrc -x immortaldir_enable immortal_halt_enable
            rm -f /usr/local/etc/rc.d/immortaldir /usr/local/etc/rc.d/immortal_halt
            ;;
        Darwin)
            rm -f /Library/LaunchDaemons/run.immortal.immortaldir.plist \
                /var/log/immortaldir.out.log /var/log/immortaldir.err.log
            ;;
    esac
    rm -f "$sbin/immortal" "$sbin/immortaldir" "$sbin/immortallog" "$bin/immortalctl"
    rm -rf "$definitions" "$runtime" "$work"
    [ "$platform" != Darwin ] || rmdir "${runtime%/*}"
}
processes_left() { ps -axo comm= | grep -E '(^|/)immortal(dir|ctl|log)?$'; }
# After a failure, stop and remove what is there, as far as that works. What
# still runs keeps its files, or nothing could control it any more.
clean_up() {
    result=$?
    trap - EXIT
    if [ "$installed" = yes ]; then
        step "Clean up after the failure"
        (stop_manager) || true
        (halt_services) || true
        if processes_left; then
            echo "::error::These processes still run, so nothing was removed." >&2
        else
            remove_files || true
        fi
    fi
    exit "$result"
}

installed=yes
trap clean_up EXIT
trap 'exit 130' HUP INT TERM

step "Install"
tar -C "$work" -xzf "$archive"
release=$(echo "$work"/immortal-"$version"-*)
[ -d "$release" ] || fail "The archive does not hold one release directory."
install_binaries
install_init_files
install -d -m 0755 "$definitions"
cat >"$definitions/$service.yml" <<YAML
---
version: 2
command: [/bin/sh, -c, "echo $service-started; exec sleep 100000"]
log:
  file: $log
YAML
"$sbin/immortal" --config "$definitions/$service.yml" --check-config >/dev/null
"$sbin/immortaldir" --once --dry-run --runtime-dir "$runtime" "$definitions"

step "Start"
start_manager
first=$(main_pid) || fail "The service did not become ready."
supervisor=$(control -o json status "$service" | sed -n 's/.*"supervisor_pid":\([0-9][0-9]*\).*/\1/p')
tries=0
until grep -q "$service-started" "$log" 2>/dev/null; do
    tries=$((tries + 1))
    [ "$tries" -lt 60 ] || fail "The service output never reached its log file."
    sleep 0.5
done
control restart "$service" >/dev/null
second=$(main_pid) || fail "The service did not come back after a restart."
[ "$first" != "$second" ] || fail "The restart kept PID $first."
gone "$first" "The restarted service"

step "Upgrade in place"
stop_manager
kill -0 "$second" 2>/dev/null || fail "Stopping the manager stopped the service."
install_binaries
start_manager
[ "$(main_pid)" = "$second" ] || fail "The upgrade replaced a running service."

step "Remove"
stop_manager
halt_services || fail "The services did not halt."
gone "$second" "The service"
gone "$supervisor" "The supervisor"
left=$(find "$runtime" -type s)
[ -z "$left" ] || fail "Sockets were left behind: $left"
[ "$platform" != FreeBSD ] || [ ! -e /var/run/immortaldir.pid ] ||
    fail "The manager left its PID file behind."
remove_files
installed=no
if processes_left; then
    fail "Immortal processes were left behind."
fi
echo "$archive installs, runs, upgrades, and uninstalls cleanly on $platform."
