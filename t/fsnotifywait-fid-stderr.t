#!/bin/sh

test_description='fanotify debug lines go to stderr, not between the events or statistics'

. ./fanotify-common.sh
. ./watch-common.sh
. ./sharness.sh

if ! fanotify_supported; then
    skip_all="fanotify is not supported"
    test_done
fi

test_expect_success 'stdout only has the events' '
    mkdir watched &&
    start_watcher fsnotifywait "Watches established." \
        --monitor --event CREATE --format %f watched &&
    touch watched/file &&
    wait_for_line file actual &&
    echo file >expect &&
    test_cmp expect actual &&
    grep "^\[fid=.*name=.file.\]" error
'

test_expect_success 'fsnotifywatch -vv prints debug lines to stderr' '
    mkdir counted &&
    start_watcher fsnotifywatch \
        "Finished establishing watches, now collecting statistics." \
        -vv --timeout 2 --event create counted &&
    touch counted/file &&
    finish_watch 0 &&
    grep "^total" actual &&
    ! grep "^fanotify_event:" actual &&
    grep "^fanotify_event: .*name=file\$" error
'

test_done
