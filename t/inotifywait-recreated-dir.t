#!/bin/sh

test_description='watches are restored when a watched subdirectory is recreated'

. ./watch-common.sh
. ./sharness.sh

start_watch() {
    start_watcher inotifywait 'Watches established.' \
        --inotify --monitor --recursive --event create,delete \
        --format "%e %w%f" tree
}

test_expect_success 'inotifywait --monitor restores the watch on a recreated subdirectory' '
    mkdir -p tree/child &&
    start_watch &&
    touch tree/child/before &&
    wait_for_line "CREATE tree/child/before" actual &&
    rm -r tree/child &&
    wait_for_line "DELETE,ISDIR tree/child" actual &&
    mkdir tree/child &&
    wait_for_line "CREATE,ISDIR tree/child" actual &&
    touch tree/child/after &&
    wait_for_line "CREATE tree/child/after" actual &&
    printf "%s\n" \
        "CREATE tree/child/before" \
        "DELETE tree/child/before" \
        "DELETE,ISDIR tree/child" \
        "CREATE,ISDIR tree/child" \
        "CREATE tree/child/after" >expect &&
    test_cmp expect actual
'

test_done
