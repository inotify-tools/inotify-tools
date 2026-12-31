#!/bin/sh

test_description='Files and directories deleted while inotifywait --recursive scans directories'

. ./watch-common.sh
. ./sharness.sh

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
        touch $files sub/file; rm $files sub/file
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

test_expect_success 'inotifywait starts while subdirectories come and go' '
    mkdir -p dirs/sub &&
    subdirs=$(for i in $(seq 100); do echo $i sub/$i; done) &&
    { (cd dirs && until test -e ../stop3 || ! kill -0 $$; do
        mkdir $subdirs; touch sub/file; rm sub/file; rmdir $subdirs
    done) & } &&
    noise=$! &&
    test_when_finished "touch stop3; wait $noise" &&
    for run in $(seq 50); do
        ../../src/inotifywait --quiet --recursive --timeout 30 --include sub/file dirs || return 1
    done
'

# The files in the first directory keep the scan busy while the others change
test_expect_success 'subdirectories are renamed and created while inotifywait starts' '
    mkdir -p renamed/1 renamed/2 renamed/3 &&
    first=$(find renamed -mindepth 1 | head -n 1) &&
    second=$(find renamed -mindepth 1 | sed -n 2p) &&
    last=$(find renamed -mindepth 1 | tail -n 1) &&
    (cd $first && seq 20000 | xargs touch) &&
    { (../../src/inotifywait --timeout 30 --event OPEN $first 2>opened &&
        mv $second renamed/new && mv $last $second && mkdir renamed/created) & } &&
    rename=$! && watcher=$rename &&
    wait_for_line "Watches established." opened &&
    start_watcher inotifywait "Watches established." \
        --monitor --recursive --event CREATE --format "%w%f" renamed &&
    wait $rename &&
    for dir in $second renamed/new renamed/created; do
        touch $dir/file && wait_for_line $dir/file actual || return 1
    done
'

test_done
