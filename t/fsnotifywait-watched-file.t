#!/bin/sh

test_description='fsnotifywait finds the path of a file that is watched itself'

. ./fanotify-common.sh
. ./watch-common.sh
. ./sharness.sh

fanotify_supported && test_set_prereq FANOTIFY
is_root || test_set_prereq NOT_ROOT
is_root && mount_tmpfs_for_fanotify root && test_set_prereq MOUNT

# Watch $1, change the file $2, and wait for an event with the path $3
check_path() {
    start_watcher fsnotifywait "Watches established." \
        --monitor --event MODIFY --format %w%f "$1" &&
    echo data >>"$2" &&
    wait_for_line "$3" actual
}

test_expect_success FANOTIFY 'the path of a watched file' '
    mkdir dir &&
    touch dir/file &&
    check_path dir/file dir/file "$(realpath dir)/file"
'

test_expect_success FANOTIFY 'the path of a file watched through a symlink' '
    mkdir target &&
    touch target/file &&
    ln -s target/file symlink &&
    check_path symlink symlink "$(realpath target)/file"
'

test_expect_success FANOTIFY 'the path of a symlink to another filesystem' '
    ln -s /proc/self/status nofollow &&
    start_watcher fsnotifywait "Watches established." --no-dereference \
        --monitor --event ATTRIB --format %w%f nofollow &&
    touch -h nofollow &&
    wait_for_line "$(pwd -P)/nofollow" actual
'

test_expect_success FANOTIFY,NOT_ROOT 'no wrong path after a symlink was changed' '
    mkdir changed &&
    touch changed/file changed/other &&
    ln -s file changed/link &&
    start_watcher fsnotifywait "Watches established." --monitor \
        --event MOVE_SELF --exclude "link$" --format "%w%f %e" changed/link &&
    ln -sfn other changed/link &&
    mv changed/file changed/moved &&
    wait_for_line " MOVE_SELF" actual
'

test_expect_success FANOTIFY,NOT_ROOT 'changes through another hard link are counted' '
    mkdir counted &&
    touch counted/other &&
    ln counted/other counted/link &&
    start_watcher fsnotifywatch "Finished establishing watches, now collecting statistics." \
        --timeout 2 --zero --event MODIFY --event MOVE_SELF counted/link &&
    echo data >>counted/other &&
    echo data >>counted/link &&
    mv counted/link counted/moved &&
    finish_watch 0 &&
    grep "^3 .*counted/link$" actual &&
    # It is the only line of the table.
    tail -n 2 actual | grep "^total "
'

test_expect_success FANOTIFY,NOT_ROOT 'changes are not counted for a file that had the path before' '
    mkdir reused &&
    touch reused/file reused/second &&
    ln -s second reused/link &&
    start_watcher fsnotifywatch "Finished establishing watches, now collecting statistics." \
        --timeout 2 --zero --event MODIFY "$(realpath reused)/file" reused/link &&
    mv reused/file reused/moved &&
    mv reused/second reused/file &&
    ln -sfn file reused/link &&
    echo data >>reused/file &&
    finish_watch 0 &&
    grep "^1 .*reused/link$" actual &&
    grep "^0 .*reused/file$" actual
'

test_expect_success FANOTIFY,NOT_ROOT 'only the name if the path is very long' '
    long=$(printf "%0200d/" $(seq 15)) &&
    mkdir -p "$long" &&
    touch "${long}file" &&
    check_path "${long}file" "${long}file" file
'

# The new path is only found on the filesystem of the working directory.
test_expect_success MOUNT 'the new path of a renamed symlink to another filesystem' '
    ln -s ../../src src &&
    mkdir root/work &&
    cd root/work &&
    test_when_finished "cd ../.." &&
    ln -s /proc/self/status before &&
    start_watcher fsnotifywait "Watches established." --no-dereference \
        --monitor --event MOVE_SELF --include "after$" --format %w%f before &&
    mv before after &&
    wait_for_line "$(pwd -P)/after" actual
'

test_expect_success MOUNT '--filesystem with a symlink to another filesystem' '
    test_when_finished "rm -rf root/sub root/link; cleanup_mounts other" &&
    mount_tmpfs other &&
    mkdir root/sub &&
    touch root/sub/file &&
    ln -s "$(realpath other)" root/link &&
    start_watcher fsnotifywait "Watches established." --filesystem \
        --monitor --event MODIFY --format %w%f root root/link &&
    echo data >>root/sub/file &&
    wait_for_line "$(realpath root)/sub/file" actual
'

test_expect_success MOUNT 'the path of a watched file on another filesystem' '
    path="$(realpath root)/dir/file" &&
    mkdir root/dir &&
    touch root/dir/file &&
    check_path root/dir/file root/dir/file "$path" &&
    # After a rename, it is not the path of a new file.
    mv root/dir root/old &&
    mkdir root/dir &&
    touch root/dir/file &&
    echo data >>root/old/file &&
    wait_for_line file actual &&
    test "$(grep -cxF "$path" actual)" = 1
'

cleanup_mounts root
test_done
