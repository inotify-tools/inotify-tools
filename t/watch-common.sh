#!/bin/sh

# Helpers for tests that run a watcher in the background as $watcher.
wait_for_line() {
    attempts=0
    until grep -Fxq "$1" "$2"; do
        kill -0 "$watcher" 2>/dev/null || return 1
        attempts=$((attempts + 1))
        test "$attempts" -lt 100 || return 1
        sleep 0.01
    done
}

finish_watch() {
    wait "$watcher"
    status=$?
    watcher=
    test "$status" -eq "$1"
}
