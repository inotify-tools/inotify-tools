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

test_expect_success 'a debug line says when the path could not be resolved' '
    mkdir gone &&
    touch gone/file &&
    start_watcher fsnotifywait "Watches established." \
        --monitor --event MODIFY --format %f gone/file &&
    kill -STOP "$watcher" &&
    test_when_finished "kill -CONT $watcher" &&
    echo data >>gone/file &&
    rm -r gone &&
    kill -CONT "$watcher" &&
    wait_for_line file actual &&
    grep "^\[fid=.*name=.file.\] (path could not be resolved)\$" error &&
    ! grep "^Failed to lookup path by directory fid" error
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

test_expect_success 'fsnotifywatch -vv says why the path could not be resolved' '
    mkdir lost &&
    touch lost/file &&
    start_watcher fsnotifywatch \
        "Finished establishing watches, now collecting statistics." \
        -vv --timeout 2 --event modify lost/file &&
    kill -STOP "$watcher" &&
    test_when_finished "kill -CONT $watcher || :" &&
    echo data >>lost/file &&
    rm -r lost &&
    kill -CONT "$watcher" &&
    finish_watch 0 &&
    grep "^Failed to lookup path by directory fid.\$" error &&
    grep "^\[fid=.*name=.file.\] (path could not be resolved)\$" error
'

test_done
