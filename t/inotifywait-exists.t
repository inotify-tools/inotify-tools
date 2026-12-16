#!/bin/sh

test_description='One-shot waits for path existence'

. ./sharness.sh

tool=../../src/inotifywait

start_wait() {
    : >error || return 1
    "$tool" --oneshot -t 4 "$@" >actual 2>error &
    watcher=$!
    test_when_finished '
        if test -n "$watcher"; then
            kill "$watcher" 2>/dev/null
            wait "$watcher" 2>/dev/null
        fi
        :
    ' || return 1
    attempts=0
    while ! grep -q "Watches established" error; do
        kill -0 "$watcher" 2>/dev/null || return 1
        attempts=$((attempts + 1))
        test "$attempts" -lt 150 || return 1
        sleep 0.01
    done
    grep -q "Setting up watches" error
}

finish_wait() {
    wait "$watcher"
    status=$?
    watcher=
    test "$status" -eq "${1:-0}" && test_must_be_empty actual
}

test_expect_success 'already satisfied conditions return silently' '
    touch present &&
    "$tool" --oneshot --exists true -t 1 present >actual 2>error &&
    test_must_be_empty actual &&
    test_must_be_empty error &&
    "$tool" --oneshot --exists false -t 1 absent &&
    "$tool" --exists false -t 1 present/ &&
    "$tool" --exists false -t 1 --type dir present &&
    ../../src/fsnotifywait --exists true -t 1 present
'

test_expect_success 'create a regular file' '
    start_wait --exists true --type file created &&
    touch created &&
    finish_wait
'

test_expect_success 'rename into place' '
    start_wait --exists true renamed &&
    mv created renamed &&
    finish_wait
'

test_expect_success 'missing ancestors created with the leaf' '
    start_wait --exists true "$PWD//a/b/c/target" &&
    mkdir -p a/b/c &&
    touch a/b/c/target &&
    finish_wait
'

test_expect_success 'watch follows a replacement ancestor' '
    start_wait --exists true a/b/c/new &&
    mv a old &&
    mkdir -p a/b/c &&
    touch a/b/c/new &&
    finish_wait
'

test_expect_success 'remove a file' '
    start_wait --exists false renamed &&
    rm renamed &&
    finish_wait
'

test_expect_success 'rename away' '
    start_wait --exists false a/b/c/new &&
    mv a/b/c/new elsewhere &&
    finish_wait
'

test_expect_success 'remove containing directory tree' '
    start_wait --exists false old/b/c/target &&
    rm -rf old &&
    finish_wait
'

test_expect_success 'wait through the wrong type' '
    start_wait --exists true --type dir changing &&
    touch changing &&
    sleep 0.1 &&
    kill -0 "$watcher" &&
    rm changing &&
    mkdir changing &&
    finish_wait
'

test_expect_success 'dangling symlink counts with --type symlink and -P' '
    start_wait --exists true --type symlink link &&
    ln -s changing/dest link &&
    finish_wait &&
    "$tool" -P -t 1 --exists true link &&
    "$tool" -t 1 --exists false link
'

test_expect_success 'follow dangling link into another directory' '
    start_wait --exists true ./link &&
    touch changing/dest &&
    finish_wait
'

test_expect_success 'follow target deletion even with another hard link' '
    ln changing/dest changing/other &&
    start_wait --exists false link &&
    rm changing/dest &&
    finish_wait
'

test_expect_success 'with -P only removing the link satisfies the wait' '
    touch changing/dest &&
    start_wait -P --exists false link &&
    rm changing/dest &&
    sleep 0.1 &&
    kill -0 "$watcher" &&
    rm link &&
    finish_wait
'

test_expect_success 'follow intermediate links under -P and wait through missing directories' '
    ln -s deeply/nested intermediate &&
    start_wait -P --exists true intermediate/target &&
    mkdir -p deeply/nested &&
    touch deeply/nested/target &&
    finish_wait
'

test_expect_success 'moving a grandparent makes the path absent' '
    start_wait --exists false deeply/nested/target &&
    mv deeply moved &&
    finish_wait
'

test_expect_success 'a type change at a symlink destination satisfies --exists false' '
    touch changing/regular &&
    ln -s changing/regular alias &&
    ln -s . changing/replacement &&
    start_wait --exists false --type file alias &&
    mv -f changing/replacement changing/regular &&
    finish_wait
'

test_expect_success 'quiet timeout has status 2' '
    test_expect_code 2 "$tool" -qq --exists true --timeout 1 absent 2>error &&
    test_must_be_empty error
'

test_expect_success 'sibling events do not reset the timeout' '
    start_wait --exists true --timeout 1 changing/absent || return 1
    (
        count=0
        while test "$count" -lt 50; do
            touch changing/noise && rm changing/noise || exit 1
            count=$((count + 1))
            sleep 0.05
        done
    ) &
    noise=$!
    test_when_finished "kill $noise 2>/dev/null; wait $noise 2>/dev/null; :" &&
    finish_wait 2 &&
    kill -0 "$noise"
'

test_expect_success 'stat errors do not count as absence' '
    ln -s cycle cycle &&
    test_expect_code 1 "$tool" --exists false cycle 2>error &&
    grep cycle error
'

test_expect_success 'invalid values and path counts' '
    test_expect_code 1 "$tool" --exists True present &&
    test_expect_code 1 "$tool" --type file present &&
    test_expect_code 1 "$tool" --exists true --type folder present &&
    test_expect_code 1 "$tool" --exists true present elsewhere &&
    test_expect_code 1 "$tool" --exists true &&
    test_expect_code 1 "$tool" --exists true -t -1 present
'

test_expect_success 'unreadable leaf file can be watched for removal' '
    touch unreadable &&
    chmod 000 unreadable &&
    test_when_finished "chmod 600 unreadable 2>/dev/null; rm -f unreadable; :" &&
    start_wait --exists false unreadable &&
    rm -f unreadable &&
    finish_wait
'

test_expect_success 'unfollowed symlink with unmet type waits until replaced' '
    ln -s nonexistent typed-link &&
    test_when_finished "rm -f typed-link; :" &&
    start_wait -P --exists true --type file typed-link &&
    rm typed-link &&
    touch typed-link &&
    finish_wait
'

test_expect_success 'incompatible options' '
    test_expect_code 1 "$tool" --monitor --oneshot present &&
    test_expect_code 1 "$tool" --oneshot -d present &&
    for opt in -m -d -r -F -S -M -c --outfile=log --no-newline @other --fromfile=present \
        --event=create --exclude=x --excludei=x --include=x --includei=x --format=x --timefmt=x
    do
        test_expect_code 1 "$tool" --exists true "$opt" present || return 1
    done
'

test_done
