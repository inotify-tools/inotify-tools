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

test_expect_success 'a directory is not reported while it is renamed to @<dir>' '
    mkdir -p renamed/dir/sub &&
    start_watch --monitor --format %w%f renamed @renamed/skip &&
    mv renamed/dir renamed/skip &&
    touch_and_wait renamed/created &&
    touch renamed/skip/hidden renamed/skip/sub/hidden &&
    mkdir renamed/skip/new &&
    touch_and_wait renamed/ready &&
    mv renamed/skip renamed/dir && touch renamed/dir/first renamed/dir/new/first &&
    touch_and_wait renamed/dir/sub/last &&
    printf "renamed/%s\n" created ready dir/first dir/new/first dir/sub/last >expect &&
    test_cmp expect actual
'

test_expect_success 'late events from a directory that became @<dir> are only followed out of it' '
    mkdir -p late/dir/sub &&
    start_watch --monitor --format %w%f late @late/skip &&
    kill -STOP "$watcher" &&
    mv late/dir late/skip &&
    mkdir late/skip/new &&
    mv late/skip/sub late/back &&
    touch late/back/first &&
    mv late/back late/final &&
    kill -CONT "$watcher" &&
    touch_and_wait late/ready &&
    touch late/skip/new/hidden &&
    touch_and_wait late/final/last &&
    printf "late/%s\n" back/first ready final/last >expect &&
    test_cmp expect actual
'

test_expect_success '@<dir> applies to a directory whose parent is renamed' '
    mkdir -p parent/old/dir &&
    start_watch --monitor --format %w%f parent @parent/new/dir/ &&
    mv parent/old parent/new &&
    touch_and_wait parent/created &&
    touch parent/new/dir/hidden &&
    touch_and_wait parent/new/last &&
    printf "parent/%s\n" created new/last >expect &&
    test_cmp expect actual
'

test_expect_success 'a directory that is mistaken for @<dir> is still reported' '
    mkdir -p swapped/dir swapped/other outside/skip &&
    start_watch --monitor --format %f swapped @swapped/skip &&
    mv swapped/dir outside/dir &&
    mv outside/skip swapped/skip &&
    mv swapped/other outside/other &&
    mv outside/dir swapped/dir &&
    touch swapped/created && wait_for_line created actual &&
    touch swapped/dir/seen &&
    touch swapped/last && wait_for_line last actual &&
    printf "%s\n" created seen last >expect &&
    test_cmp expect actual
'

test_expect_success 'files are still reported after @<dir> is moved into a new directory' '
    mkdir -p out/dir/sub &&
    start_watch --monitor --format %f out @out/skip &&
    mv out/dir out/skip &&
    touch out/ready && wait_for_line ready actual &&
    kill -STOP "$watcher" &&
    mkdir out/new &&
    mv out/skip out/new/dir &&
    touch out/new/dir/sub/first out/new/dir/sub/second &&
    mv out/new out/final &&
    kill -CONT "$watcher" &&
    wait_for_line second actual &&
    grep -Fx first actual
'

test_expect_success 'files are still reported while @<dir> is outside for a moment' '
    mkdir -p moment/dir/sub &&
    start_watch --monitor --format %f moment @moment/skip &&
    mv moment/dir moment/skip &&
    touch moment/ready && wait_for_line ready actual &&
    kill -STOP "$watcher" &&
    mv moment/skip moved-out &&
    touch moved-out/sub/first moved-out/sub/second &&
    mv moved-out moment/skip &&
    kill -CONT "$watcher" &&
    wait_for_line second actual
'

test_expect_success 'files are still reported after @<dir> came back from outside' '
    mkdir -p back/dir/sub &&
    start_watch --monitor --format %f back @back/skip &&
    mv back/dir back/skip &&
    touch back/renamed && wait_for_line renamed actual &&
    mv back/skip came-back &&
    touch back/outside && wait_for_line outside actual &&
    mv came-back back/skip &&
    touch back/ready && wait_for_line ready actual &&
    sleep 1 &&
    kill -STOP "$watcher" &&
    mkdir back/new &&
    mv back/skip/sub back/new/sub &&
    touch back/new/sub/first &&
    mv back/new/sub back/skip/sub &&
    kill -CONT "$watcher" &&
    wait_for_line first actual
'

test_expect_success 'files are still reported after another directory replaced @<dir>' '
    mkdir -p staged/dir/sub &&
    start_watch --monitor --format %f staged @staged/skip &&
    mv staged/dir staged/skip &&
    touch staged/ready && wait_for_line ready actual &&
    kill -STOP "$watcher" &&
    mkdir -p staged/new/empty &&
    mv staged/skip staged/new/dir &&
    mv staged/new/empty staged/skip &&
    touch staged/new/dir/first staged/new/dir/sub/second &&
    rmdir staged/skip &&
    mv staged/new/dir staged/skip &&
    kill -CONT "$watcher" &&
    wait_for_line second actual &&
    grep -Fx first actual
'

mkdir ex1 ex2 && mv --exchange -T ex1 ex2 2>/dev/null && test_set_prereq EXCHANGE

test_expect_success EXCHANGE 'files are still reported after @<dir> was exchanged' '
    mkdir -p exch/dir/sub exch/skip/sub exch/new outside &&
    start_watch --monitor --format %f exch @exch/skip &&
    kill -STOP "$watcher" &&
    mv --exchange -T exch/dir exch/skip &&
    mv exch/skip outside/skip &&
    mv outside/skip exch/skip &&
    mkdir exch/made &&
    mv exch/skip/sub exch/made/sub &&
    touch exch/made/sub/x &&
    mv exch/made/sub exch/skip/sub &&
    mv exch/skip exch/new/skip &&
    kill -CONT "$watcher" &&
    touch exch/away && wait_for_line away actual &&
    mv exch/new/skip exch/skip &&
    touch exch/ready && wait_for_line ready actual &&
    sleep 1 &&
    kill -STOP "$watcher" &&
    mv exch/skip/sub exch/made/sub &&
    touch exch/made/sub/first &&
    mv exch/made/sub exch/skip/sub &&
    kill -CONT "$watcher" &&
    wait_for_line first actual
'

test_expect_success 'files are still reported while a listed directory is somewhere else' '
    mkdir -p top/dir &&
    start_watch --monitor --format %f top @top/skip &&
    mv top/dir top/skip &&
    touch top/ready && wait_for_line ready actual &&
    mv top top-moved &&
    touch top-moved/away && wait_for_line away actual &&
    sleep 1 &&
    kill -STOP "$watcher" &&
    touch top-moved/skip/first &&
    mv top-moved top &&
    kill -CONT "$watcher" &&
    wait_for_line first actual
'

test_expect_success 'files are still reported while a listed symlink is somewhere else' '
    mkdir -p real/dir links &&
    ln -s ../real links/dir &&
    start_watch --monitor --format %f links links/dir @links/dir/skip &&
    mv links/dir/dir links/dir/skip &&
    touch links/ready && wait_for_line ready actual &&
    sleep 1 &&
    kill -STOP "$watcher" &&
    mv links/dir links/moved &&
    touch links/moved/skip/first &&
    mv links/moved links/dir &&
    kill -CONT "$watcher" &&
    wait_for_line first actual
'

test_expect_success 'renames of a listed directory do not extend the timeout' '
    mkdir waiting &&
    start_watch --monitor waiting @waiting/skip &&
    {
        (
            for _ in $(seq 100); do
                mv waiting away && mv away waiting && sleep 0.05 || exit 1
            done
            touch finished
        ) &
    } &&
    renames=$! &&
    test_when_finished "kill $renames; wait $renames; :" &&
    finish_watch 2 &&
    kill -0 "$renames" &&
    test ! -e finished
'

test_expect_success 'files in a directory renamed to @<dir> do not extend the timeout' '
    mkdir -p silent/dir &&
    start_watch --monitor silent @silent/skip &&
    mv silent/dir silent/skip &&
    {
        (
            for i in $(seq 100); do
                touch "silent/skip/$i" && mkdir silent/skip/sub &&
                rmdir silent/skip/sub && sleep 0.05 || exit 1
            done
            touch written
        ) &
    } &&
    writes=$! &&
    test_when_finished "kill $writes; wait $writes; :" &&
    finish_watch 2 &&
    test_must_be_empty actual &&
    kill -0 "$writes" &&
    test ! -e written
'

test_expect_success 'a file created before the timeout is reported after hidden events' '
    mkdir -p queued/dir &&
    start_watch --monitor --format %f queued @queued/skip &&
    mv queued/dir queued/skip &&
    kill -STOP "$watcher" &&
    touch queued/skip/hidden &&
    mv queued queued-moved && mv queued-moved queued &&
    touch queued/seen &&
    sleep 2 &&
    kill -CONT "$watcher" &&
    finish_watch 2 &&
    echo seen >expect &&
    test_cmp expect actual
'

test_expect_success 'files are still reported if a filter hides that @<dir> was renamed' '
    mkdir -p filtered/dir/sub &&
    start_watch --monitor --exclude "sub/?$" --format %f filtered @filtered/skip &&
    mv filtered/dir filtered/skip &&
    touch filtered/ready && wait_for_line ready actual &&
    kill -STOP "$watcher" &&
    mv filtered/skip/sub filtered/seen &&
    touch filtered/seen/first &&
    mv filtered/seen filtered/skip/sub &&
    kill -CONT "$watcher" &&
    wait_for_line first actual
'

test_expect_success '@<dir> applies again after several quick renames' '
    mkdir -p quick/dir quick/one &&
    start_watch --monitor --format %f quick @quick/skip &&
    kill -STOP "$watcher" &&
    mv quick/dir quick/skip &&
    mv quick/one quick/two &&
    mv quick/two quick/one &&
    kill -CONT "$watcher" &&
    touch quick/ready && wait_for_line ready actual &&
    sleep 1 &&
    touch quick/skip/hidden &&
    touch quick/last && wait_for_line last actual &&
    ! grep hidden actual
'

test_expect_success 'the target of a symlink in @<dir> is still reported' '
    mkdir -p linked/dir target &&
    ln -s ../../target linked/dir/link &&
    start_watch --monitor --format %f linked linked/dir/link target @linked/skip &&
    mv linked/dir linked/skip &&
    mkdir target/new && wait_for_line new actual &&
    touch linked/ready && wait_for_line ready actual &&
    touch target/new/seen && wait_for_line seen actual
'

test_expect_success 'two renames in a row replace @<dir> below a listed symlink' '
    mkdir -p releases/old releases/tmp/sub &&
    ln -s releases current &&
    start_watch --monitor --format %w%f current @current/build &&
    mv current/old current/build &&
    touch_and_wait current/ready &&
    kill -STOP "$watcher" &&
    mv current/build current/prev &&
    mv current/tmp current/build &&
    touch current/build/sub/hidden current/prev/seen &&
    kill -CONT "$watcher" &&
    wait_for_line current/prev/seen actual &&
    printf "current/%s\n" ready prev/seen >expect &&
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
