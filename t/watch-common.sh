#!/bin/sh

# Helpers for tests that run a watcher in the background as $watcher.

# Wait until the file $2 has the line $1, at least 10 seconds: changing many files
# can take more than a second on a busy machine.
wait_for_line() {
    attempts=0
    until grep -Fxq "$1" "$2"; do
        kill -0 "$watcher" 2>/dev/null || return 1
        attempts=$((attempts + 1))
        test "$attempts" -lt 1000 || return 1
        sleep 0.01
    done
}

# Run ../../src/$1 with the arguments after $2, until it prints the line $2.
# It is stopped when the test ends.
start_watcher() {
    tool=$1
    ready=$2
    shift 2
    # Discard the previous watcher's readiness line before starting a new one.
    rm -f actual error || return 1
    "../../src/$tool" "$@" >actual 2>error &
    watcher=$!
    test_when_finished '
        if test -n "$watcher"; then
            kill "$watcher" 2>/dev/null
            wait "$watcher" 2>/dev/null
        fi
        :
    ' || return 1
    wait_for_line "$ready" error
}

finish_watch() {
    wait "$watcher"
    status=$?
    watcher=
    test "$status" -eq "$1"
}
