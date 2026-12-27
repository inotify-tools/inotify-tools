#!/bin/sh

test_description='@<file> excludes a directory from recursive inotifywatch runs'

. ./watch-common.sh
. ./fanotify-common.sh
. ./sharness.sh

fanotify_supported && test_set_prereq FANOTIFY

start_watch() {
    start_watcher inotifywatch \
        'Finished establishing watches, now collecting statistics.' \
        --inotify --recursive --timeout 2 --event create --verbose "$@"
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

# --zero also lists the watched directories without events, as "<dir>/".
test_expect_success FANOTIFY 'inotifywatch does not watch a recreated relative @<dir> with fanotify' '
    mkdir -p fan/skip &&
    start_watch --fanotify --zero fan @fan/skip &&
    rmdir fan/skip &&
    mkdir fan/skip fan/new &&
    finish_watch 0 &&
    grep "/fan/new/$" actual &&
    ! grep "/fan/skip/$" actual
'

test_expect_success FANOTIFY 'inotifywatch matches relative @<dir> to a full listed path with fanotify' '
    mkdir -p full/keep full/skip &&
    start_watch --fanotify "$PWD/full" @full/skip &&
    touch full/skip/hidden full/keep/seen &&
    finish_watch 0 &&
    grep "/full/keep/seen$" actual &&
    ! grep "/full/skip/hidden$" actual
'

test_done
