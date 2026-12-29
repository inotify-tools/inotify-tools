#!/bin/sh

test_description='fsnotifywait prints [fid=...] lines to stderr, not between the events'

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

test_done
