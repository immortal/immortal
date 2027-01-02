# Record the running state and ask for a normal restart.
. "$HOME/drills/lib.sh"
manager_running; both_ready 10; snapshot; sleep 3
if [ $OS = Linux ]; then id=$(cat /proc/sys/kernel/random/boot_id); again='systemctl reboot'
else id=$(sysctl -n kern.boottime); again='shutdown -r now'; fi
echo "$id" | sudo tee $STATE/boot.before
date -u +%FT%TZ | sudo tee $STATE/reboot.requested
nohup sh -c "sleep 4; sudo $again" > /dev/null 2>&1 < /dev/null &
echo "restart scheduled"
