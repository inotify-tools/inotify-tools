#!/bin/sh

test_description='@<file> excludes a directory from recursive watches'

. ./watch-common.sh
. ./fanotify-common.sh
. ./sharness.sh

fanotify_supported && test_set_prereq FANOTIFY

start_watch() {
    start_watcher inotifywait 'Watches established.' \
        --inotify --timeout 2 --event CREATE --recursive "$@"
}

# /proc/<pid>/fdinfo lists inotify watches on Linux; FreeBSD and other
# libinotify platforms have no equivalent, so the count checks are optional.
[ -d /proc/self/fdinfo ] && test_set_prereq PROC_FDINFO

# Number of inotify watches held by the running watcher.
watched_dirs() {
    cat /proc/"$watcher"/fdinfo/* 2>/dev/null | grep -c '^inotify wd:'
}

# Without /proc/<pid>/fdinfo (e.g. FreeBSD with libinotify) the count is
# skipped. The event checks still fail if a watched excluded directory
# reports its events, but a watch that is kept and merely filtered would go
# unnoticed there: there is no portable way to query the kernel watch list.
check_watched_dirs() {
    if test_have_prereq PROC_FDINFO; then
        test "$(watched_dirs)" -eq "$1"
    fi
}

# Events are handled in order, so once this one is reported, the watches for
# all earlier directories are settled.
touch_and_wait() {
    touch "$1" && wait_for_line "$1" actual
}

test_expect_success 'relative @<dir> is not watched recursively' '
    mkdir -p tree/keep tree/skip &&
    start_watch tree @tree/skip &&
    check_watched_dirs 2 &&
    touch tree/skip/hidden &&
    touch tree/keep/seen &&
    finish_watch 0 &&
    printf "tree/keep/ CREATE seen\n" >expect &&
    test_cmp expect actual
'

test_expect_success 'absolute @<dir> is not watched recursively' '
    mkdir -p "$PWD/abs/keep" "$PWD/abs/skip" &&
    start_watch "$PWD/abs" "@$PWD/abs/skip" &&
    check_watched_dirs 2 &&
    touch abs/skip/hidden &&
    touch abs/keep/seen &&
    finish_watch 0 &&
    printf "%s/abs/keep/ CREATE seen\n" "$PWD" >expect &&
    test_cmp expect actual
'

test_expect_success 'an explicitly included directory is watched despite @<dir>' '
    mkdir -p explicit/keep explicit/skip &&
    start_watch explicit @explicit/skip explicit/skip &&
    check_watched_dirs 3 &&
    touch explicit/skip/seen &&
    finish_watch 0 &&
    printf "explicit/skip/ CREATE seen\n" >expect &&
    test_cmp expect actual
'

test_expect_success 'recreated @<dir> stays unwatched' '
    mkdir -p again/skip &&
    start_watch --monitor --format %w%f again @again/skip &&
    rmdir again/skip &&
    mkdir again/skip &&
    touch_and_wait again/created &&
    check_watched_dirs 1 &&
    touch again/skip/hidden &&
    touch_and_wait again/last &&
    printf "again/%s\n" skip created last >expect &&
    test_cmp expect actual
'

test_expect_success 'moved-in @<dir> is not watched, also below a new parent' '
    mkdir -p moved incoming/skip incoming/sub/skip &&
    start_watch --monitor --format %w%f moved @moved/skip/ @moved/sub/skip &&
    mv incoming/skip incoming/sub moved/ &&
    touch_and_wait moved/created &&
    check_watched_dirs 2 &&
    touch moved/skip/hidden moved/sub/skip/hidden &&
    touch_and_wait moved/sub/last &&
    printf "moved/%s\n" created sub/last >expect &&
    test_cmp expect actual
'

test_expect_success 'explicitly included paths are watched again despite @<dir>' '
    mkdir -p both/skip both/parent/keep incoming/parent/keep &&
    start_watch --monitor --format %w%f both @both/skip both/skip \
        @both/parent ./both/parent/keep &&
    rm -r both/skip both/parent &&
    mkdir both/skip &&
    mv incoming/parent both/ &&
    touch_and_wait both/created &&
    touch_and_wait both/skip/last &&
    touch_and_wait both/parent/keep/last
'

test_expect_success 'listed paths match @<dir> through absolute names, .. and symlinks' '
    mkdir -p mixed/other mixed/abs/keep mixed/dot/keep mixed/link/keep mixed/in \
        new/abs/keep new/dot/keep new/link/keep new/in/keep real/skip &&
    ln -s mixed alias && ln -s real root && ln -s ../other mixed/in/keep &&
    start_watch --monitor --format %w%f mixed @mixed/abs "$PWD/mixed/abs/keep" \
        @mixed/dot mixed/other/../dot/keep @mixed/link alias/link/keep \
        @mixed/in mixed/in/keep root @root/skip real/skip &&
    rm -r mixed/abs mixed/dot mixed/link mixed/in real/skip &&
    mv new/* mixed/ &&
    mkdir real/skip &&
    touch_and_wait mixed/created &&
    touch_and_wait mixed/abs/keep/last &&
    touch_and_wait mixed/dot/keep/last &&
    touch_and_wait mixed/link/keep/last &&
    touch_and_wait mixed/in/keep/last &&
    touch_and_wait root/skip/last
'

test_expect_success '@<dir> stays unwatched if a listed path only passes through it' '
    mkdir -p past/skip past/other &&
    start_watch --monitor --format %w%f past @past/skip past/skip/../other &&
    rmdir past/skip &&
    mkdir past/skip &&
    touch_and_wait past/created &&
    touch past/skip/hidden &&
    touch_and_wait past/last &&
    printf "past/%s\n" skip created last >expect &&
    test_cmp expect actual
'

test_expect_success FANOTIFY 'recreated relative @<dir> stays unwatched with fanotify' '
    mkdir -p fan/skip fan/dot &&
    start_watch --fanotify --monitor --format %w%f fan @fan/skip @./fan/dot &&
    rmdir fan/skip fan/dot &&
    mkdir fan/skip fan/dot &&
    touch_and_wait "$PWD/fan/created" &&
    touch fan/skip/hidden fan/dot/hidden &&
    touch_and_wait "$PWD/fan/last" &&
    ! grep "/hidden$" actual
'

test_expect_success FANOTIFY 'relative @<dir> matches a full listed path with fanotify' '
    mkdir -p full/skip full/out/in &&
    start_watch --fanotify --monitor --format %w%f \
        "$PWD/full" "$PWD/full/out/in" @full/skip @./full/out/ &&
    touch full/skip/hidden full/out/hidden &&
    touch_and_wait "$PWD/full/out/in/seen" &&
    rm -r full/skip &&
    mkdir full/skip &&
    touch_and_wait "$PWD/full/created" &&
    touch full/skip/hidden &&
    mv full/skip full/keep &&
    touch_and_wait "$PWD/full/moved" &&
    touch_and_wait "$PWD/full/keep/seen" &&
    ! grep "/hidden$" actual
'

test_expect_success '@<dir> exclusions are read from --fromfile' '
    mkdir -p listed/keep listed/skip &&
    printf "listed\n@listed/skip\n" >watch-list &&
    start_watch --fromfile watch-list &&
    check_watched_dirs 2 &&
    touch listed/skip/hidden &&
    touch listed/keep/seen &&
    finish_watch 0 &&
    printf "listed/keep/ CREATE seen\n" >expect &&
    test_cmp expect actual
'

test_expect_success '--fromfile @<dir> with a trailing slash combines with command-line paths' '
    mkdir -p combined/keep combined/skip &&
    printf "@combined/skip/\n" >excludes &&
    start_watch --fromfile excludes combined &&
    check_watched_dirs 2 &&
    touch combined/skip/hidden &&
    touch combined/keep/seen &&
    finish_watch 0 &&
    printf "combined/keep/ CREATE seen\n" >expect &&
    test_cmp expect actual
'

test_done
