#!/usr/bin/env bash
# Exercise the process check of the archive install test, which itself needs root
# and a disposable host.
set -euo pipefail
root=$(git rev-parse --show-toplevel)
gone=$(sed -n '/^gone() {$/,/^}$/p' "$root/.github/scripts/test-archive.sh")
[[ -n "$gone" ]] || { echo "test-archive.sh has no gone function." >&2; exit 1; }
# expect STATUS PID WHAT
expect() {
    local status=0
    sh -c "fail() { echo \"\$*\" >&2; exit 1; }; sleep() { exit 3; }; $gone; gone \"\$1\" Process" sh "$2" 2>/dev/null || status=$?
    [[ "$status" == "$1" ]] || { echo "$3: status $status, expected $1" >&2; exit 1; }
    echo "Passed: $3"
}
expect 1 "" "a missing PID is refused"
expect 1 "none" "a PID that is not a number is refused"
expect 1 "0" "PID 0 is refused"
expect 3 "$$" "a running process is waited for"
sh -c : &
ended=$!
wait "$ended"
expect 0 "$ended" "an ended process is accepted"

clean_up=$(sed -n '/^clean_up() {$/,/^}$/p' "$root/.github/scripts/test-archive.sh")
[[ -n "$clean_up" ]] || { echo "test-archive.sh has no clean_up function." >&2; exit 1; }
# expect_clean_up EXPECTED INSTALLED RUNNING WHAT
expect_clean_up() {
    local steps status=0
    steps=$(sh -c "set -eu
        step() { :; }; remove_files() { echo removed; }
        stop_manager() { echo stopped; exit 1; }; halt_services() { echo halted; return 1; }
        processes_left() { $3; }; installed=$2
        $clean_up
        trap clean_up EXIT
        exit 7" 2>/dev/null) || status=$?
    [[ "$status $(echo $steps)" == "$1" ]] || { echo "$4: got '$status $steps'" >&2; exit 1; }
    echo "Passed: $4"
}
expect_clean_up "7 stopped halted removed" yes false "a failed drill is cleaned up and stays failed"
expect_clean_up "7 stopped halted" yes true "what still runs keeps its files"
expect_clean_up "7 " no false "nothing is removed twice"
