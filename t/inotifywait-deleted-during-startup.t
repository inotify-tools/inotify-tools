#!/bin/sh

test_description='Files deleted while inotifywait --recursive scans directories'

. ./watch-common.sh
. ./sharness.sh

# FreeBSD's inotify_add_watch() looks up each name itself and can fail with ENOENT
if [ "$(uname)" = "FreeBSD" ]; then
    skip_all="FreeBSD can fail to watch a directory while files in it disappear"
    test_done
fi

# With both files gone, GNU find only prints the second if readdir() gave its type
mkdir types && touch types/a types/b
if find --version >/dev/null 2>&1 &&
    [ "$(find types -type f -exec rm -f types/a types/b \; -print 2>/dev/null | wc -l)" -eq 1 ]; then
    skip_all="This filesystem does not report file types"
    test_done
fi

# Waiting for sub/file catches a scan that ends at a missing file listed before sub
test_expect_success 'inotifywait starts while files come and go (needs a filesystem that reports file types)' '
    mkdir -p tree/sub &&
    files=$(for i in $(seq 500); do echo $i sub/$i; done) &&
    { (cd tree && until test -e ../stop || ! kill -0 $$; do
        touch $files sub/file; rm $files
    done) & } &&
    noise=$! &&
    test_when_finished "touch stop; wait $noise" &&
    for run in $(seq 100); do
        ../../src/inotifywait --quiet --recursive --timeout 30 --include sub/file tree || return 1
    done
'

test_expect_success 'a directory is moved in while files come and go in it' '
    mkdir -p watched busy/sub &&
    files=$(for i in $(seq 500); do echo $i sub/$i; done) &&
    { (cd busy && until test -e "$SHARNESS_TRASH_DIRECTORY/stop2" || ! kill -0 $$; do
        touch $files sub/file; rm $files sub/file
    done) & } &&
    noise=$! &&
    test_when_finished "touch stop2; wait $noise" &&
    for run in $(seq 20); do
        start_watcher inotifywait "Watches established." \
            --monitor --recursive --event CREATE --format "%w%f" watched &&
        mv busy watched/busy &&
        wait_for_line watched/busy/sub/file actual &&
        kill $watcher &&
        { wait $watcher || :; } &&
        mv watched/busy busy || return 1
    done
'

test_done
