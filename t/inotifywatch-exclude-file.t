#!/bin/sh

test_description='@<file> excludes a directory from recursive inotifywatch runs'

. ./watch-common.sh
. ./sharness.sh

start_watch() {
    rm -f actual error || return 1
    ../../src/inotifywatch --inotify --recursive --timeout 2 --event create \
        --verbose "$@" >actual 2>error &
    watcher=$!
    test_when_finished '
        if test -n "$watcher"; then
            kill "$watcher" 2>/dev/null
            wait "$watcher" 2>/dev/null
        fi
        :
    ' || return 1
    wait_for_line 'Finished establishing watches, now collecting statistics.' error
}

test_expect_success 'inotifywatch does not watch @<dir> recursively' '
    mkdir -p stats/keep stats/skip &&
    start_watch stats @stats/skip &&
    wait_for_line "Total of 2 watches." error &&
    touch stats/keep/seen stats/skip/hidden &&
    finish_watch 0 &&
    grep "stats/keep/" actual &&
    ! grep "stats/skip/" actual
'

test_expect_success 'inotifywatch watches an explicitly included directory despite @<dir>' '
    mkdir -p both/keep both/skip &&
    start_watch both @both/skip both/skip &&
    wait_for_line "Total of 3 watches." error &&
    touch both/keep/seen both/skip/seen &&
    finish_watch 0 &&
    grep "both/keep/" actual &&
    grep "both/skip/" actual
'

test_expect_success 'inotifywatch reads @<dir> exclusions from --fromfile' '
    mkdir -p listed/keep listed/skip &&
    printf "listed\n@listed/skip/\n" >watch-list &&
    start_watch --fromfile watch-list &&
    wait_for_line "Total of 2 watches." error &&
    touch listed/keep/seen listed/skip/hidden &&
    finish_watch 0 &&
    grep "listed/keep/" actual &&
    ! grep "listed/skip/" actual
'

test_done
