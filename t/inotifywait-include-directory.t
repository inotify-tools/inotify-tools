#!/bin/sh

test_description='Include filters report matching directory events'

. ./sharness.sh

start_watch() {
    watchdir=$1
    shift
    mkdir "$watchdir" || return 1
    # Discard the previous watcher's readiness line before starting a new one.
    rm -f actual error || return 1
    ../../src/inotifywait --inotify --timeout 2 --event CREATE "$@" \
        "$watchdir" >actual 2>error &
    watcher=$!
    noise_pid=
    test_when_finished '
        for pid in "$watcher" "$noise_pid"; do
            if test -n "$pid"; then
                kill "$pid" 2>/dev/null
                wait "$pid" 2>/dev/null
            fi
        done
        :
    ' || return 1
    wait_for_line 'Watches established.' error
}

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

test_expect_success 'report a matching directory creation with include' '
    start_watch matching --include "/foo_.*$" &&
    mkdir matching/foo_dir &&
    finish_watch 0 &&
    printf "matching/ CREATE,ISDIR foo_dir\n" >expect &&
    test_cmp expect actual
'

test_expect_success 'includei reports a matching directory in custom output' '
    start_watch formatted --includei "/foo_.*$" --format "%e|%f" &&
    mkdir formatted/FOO_dir &&
    finish_watch 0 &&
    printf "CREATE,ISDIR|FOO_dir\n" >expect &&
    test_cmp expect actual
'

test_expect_success 'include still reports a matching file' '
    start_watch file --include "/foo_.*$" &&
    touch file/foo_file &&
    finish_watch 0 &&
    printf "file/ CREATE foo_file\n" >expect &&
    test_cmp expect actual
'

test_expect_success 'unfiltered directory creation is unchanged' '
    start_watch unfiltered &&
    mkdir unfiltered/foo_dir &&
    finish_watch 0 &&
    printf "unfiltered/ CREATE,ISDIR foo_dir\n" >expect &&
    test_cmp expect actual
'

test_expect_success 'nonmatching directory does not satisfy a recursive single wait' '
    start_watch single --recursive --include "/foo_.*$" &&
    mkdir single/other &&
    finish_watch 2 &&
    test_must_be_empty actual
'

start_noise() {
    (
        for i in $(seq 24); do
            mkdir "noisy/other_$i" || exit 1
            printf "started\n" >noise-started
            sleep 0.1
        done
        touch noise-finished
    ) &
    noise_pid=$!
    wait_for_line started noise-started
}

test_expect_success 'nonmatching directory traffic cannot extend the one-shot timeout' '
    start_watch noisy --recursive --include "/target$" --timeout 1 &&
    start_noise &&
    finish_watch 2 &&
    test_must_be_empty actual &&
    test ! -e noise-finished &&
    kill -0 "$noise_pid"
'

test_expect_success 'one-shot wait reports a match before the deadline after a nonmatch' '
    start_watch timed --recursive --include "/target$" &&
    mkdir timed/other timed/target &&
    finish_watch 0 &&
    printf "timed/ CREATE,ISDIR target\n" >expect &&
    test_cmp expect actual
'

test_expect_success 'untimed single wait still ignores nonmatches and reports a match' '
    start_watch untimed --recursive --include "/target$" --timeout 0 &&
    mkdir untimed/other untimed/target &&
    wait_for_line "untimed/ CREATE,ISDIR target" actual &&
    finish_watch 0 &&
    printf "untimed/ CREATE,ISDIR target\n" >expect &&
    test_cmp expect actual
'

test_expect_success 'recursive monitor reports matching directories and watches nonmatching ones' '
    start_watch recursive --monitor --recursive --include "/foo_[^/]*$" --format "%e %w%f" &&
    mkdir recursive/other recursive/foo_dir &&
    touch recursive/foo_sync &&
    wait_for_line "CREATE recursive/foo_sync" actual &&
    touch recursive/other/foo_file &&
    finish_watch 2 &&
    printf "%s\n" "CREATE,ISDIR recursive/foo_dir" "CREATE recursive/foo_sync" \
        "CREATE recursive/other/foo_file" >expect &&
    test_cmp expect actual
'

test_expect_success 'recursive monitor filters moved-in directories without losing their watches' '
    mkdir foo_incoming other_incoming &&
    start_watch moved --monitor --recursive --event MOVED_TO \
        --include "/foo_[^/]*$" --format "%e %w%f" &&
    mv foo_incoming other_incoming moved/ &&
    touch moved/foo_sync &&
    wait_for_line "CREATE moved/foo_sync" actual &&
    touch moved/other_incoming/foo_file &&
    finish_watch 2 &&
    printf "%s\n" "MOVED_TO,ISDIR moved/foo_incoming" "CREATE moved/foo_sync" \
        "CREATE moved/other_incoming/foo_file" >expect &&
    test_cmp expect actual
'

test_done
