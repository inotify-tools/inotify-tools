#!/bin/sh

test_description='inotifywait --monitor and a log inside the watched directory'

. ./watch-common.sh
. ./sharness.sh

test "$(uname)" = "FreeBSD" || test_set_prereq NOT_FREEBSD
test "$(uname)" = "Linux" && test_set_prereq LINUX
test "$(id -u)" = 0 || test_set_prereq NOT_ROOT
# SELinux on Fedora does not allow this
../../src/inotifywait --timeout 1 /proc/self/fd/1 2>&1 |
    grep -q "Permission denied" || test_set_prereq WATCH_PIPE

test_expect_success 'writes to the own log are not reported' '
    mkdir watched &&
    start_watcher inotifywait "Watches established." \
        --monitor --event MODIFY --format "%e %f" \
        --outfile watched/log watched &&
    echo data >watched/first &&
    wait_for_line "MODIFY first" watched/log &&
    mv watched/log watched/renamed &&
    echo data >watched/second &&
    wait_for_line "MODIFY second" watched/renamed &&
    sleep 1 &&
    # Our last write before the rename can still be reported, once
    test "$(grep -c "^MODIFY log$" watched/renamed)" -le 1 &&
    printf "%s\n" "MODIFY first" "MODIFY second" >expect &&
    grep -v "^MODIFY log$" watched/renamed >lines &&
    test_cmp expect lines
'

# FreeBSD reports our own writes under each name of the log
test_expect_success NOT_FREEBSD 'writes to another name of the log are reported' '
    mkdir links &&
    touch outside &&
    ln outside links/inside &&
    start_watcher inotifywait "Watches established." \
        --monitor --event MODIFY --format "%e %f" --outfile outside links &&
    exec 7<outside &&
    rm outside &&
    for i in 1 2 3; do
        echo "from another program" >>links/inside || return 1
        # Unread events of the same kind become one
        for try in $(seq 100); do
            test "$(grep -c "MODIFY inside" links/inside)" -ge $i && break
            sleep 0.01
        done
    done &&
    test "$(grep -c "MODIFY inside" links/inside)" -ge 3 &&
    exec 7<&-
'

test_expect_success NOT_FREEBSD 'another name of the log ends in " (deleted)"' '
    mkdir suffix &&
    touch suffix/log &&
    ln suffix/log "suffix/log (deleted)" &&
    start_watcher inotifywait "Watches established." \
        --monitor --event MODIFY --format "%e %f" --exclude "/log$" \
        --outfile suffix/log suffix &&
    rm suffix/log &&
    echo "from another program" >>"suffix/log (deleted)" &&
    wait_for_line "MODIFY log (deleted)" "suffix/log (deleted)"
'

test_expect_success 'new files with the old name of the log are reported' '
    mkdir rotated &&
    start_watcher inotifywait "Watches established." \
        --monitor --event MODIFY --format "%e %f" --outfile rotated/log rotated &&
    exec 7<rotated/log &&
    echo data >rotated/first &&
    wait_for_line "MODIFY first" rotated/log &&
    mv rotated/log old &&
    rm old &&
    sleep 0.1 &&
    cat <&7 >/dev/null &&
    kill -STOP $watcher &&
    test_when_finished "kill -CONT $watcher" &&
    for i in 1 2 3; do
        echo data >rotated/log && mv rotated/log rotated/done &&
            echo data >rotated/other || return 1
    done &&
    kill -CONT $watcher &&
    sleep 0.5 &&
    test "$(grep -c "MODIFY log" <&7)" -ge 3 &&
    exec 7<&-
'

# Not a regular file, but it can be watched, and then our writes come back as
# events
test_expect_success LINUX 'writes to a watched named pipe are not reported' '
    mkfifo pipe &&
    touch other &&
    exec 7<>pipe &&
    start_watcher inotifywait "Watches established." \
        --monitor --event MODIFY --outfile pipe pipe other &&
    echo data >pipe &&
    echo data >>other &&
    { timeout 1 cat <&7 >lines || true; } &&
    kill -0 "$watcher" &&
    printf "%s\n" data "other MODIFY " >expect &&
    test_cmp expect lines &&
    exec 7<&-
'

test_expect_success LINUX,WATCH_PIPE 'writes to a pipe watched as /proc/self/fd/1 are not reported' '
    rm -f error &&
    touch other &&
    {
        ../../src/inotifywait --monitor --event MODIFY /proc/self/fd/1 other \
            2>error &
        watcher=$!
        wait_for_line "Watches established." error && echo data &&
            echo data >>other && sleep 1
        kill "$watcher" && echo "still running"
    } | cat >lines &&
    printf "%s\n" data "other MODIFY " "still running" >expect &&
    test_cmp expect lines
'

# On Linux, this also removes the setuid bit, in the same event
test_expect_success LINUX,NOT_ROOT 'another program empties a setuid log' '
    mkdir setuid &&
    touch setuid/log &&
    chmod u+s setuid/log &&
    start_watcher inotifywait "Watches established." \
        --monitor --event ATTRIB --format "%e %f" --outfile setuid/log setuid &&
    : >setuid/log &&
    wait_for_line "MODIFY,ATTRIB log" setuid/log
'

test_expect_success 'a log in a directory with the name of a renamed one' '
    mkdir live next &&
    start_watcher inotifywait "Watches established." \
        --monitor --event MODIFY --format "%e %f" --outfile next/app.log live &&
    mv live old &&
    mv next live &&
    echo data >old/app.log &&
    wait_for_line "MODIFY app.log" live/app.log
'

# On UFS, FreeBSD does not report the first write to the log after the move.
# Then nothing separates the two moves, and they look like a rename.
test_expect_success NOT_FREEBSD 'a directory moved in after another one was moved out' '
    mkdir -p tree/first incoming &&
    start_watcher inotifywait "Watches established." \
        --monitor --recursive --event MOVE --event MODIFY --format "%e %w%f" \
        --outfile tree/log tree &&
    mv tree/first outgoing &&
    wait_for_line "MOVED_FROM,ISDIR tree/first" tree/log &&
    mv incoming tree/second &&
    wait_for_line "MOVED_TO,ISDIR tree/second" tree/log &&
    echo data >tree/second/new &&
    wait_for_line "MODIFY tree/second/new" tree/log
'

test_done
