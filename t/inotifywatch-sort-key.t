#!/bin/sh

test_description='inotifywatch refuses to sort by `move'"'"' and `close'"'"'

They stand for two events each, so there is no single count to sort by.
'

. ./sharness.sh

refuses_sort_key() {
    test_expect_code 1 ../../src/inotifywatch "$1" "$2" --timeout 1 . 2>error &&
    grep "Cannot sort by .$2. event; please use .$3. or .$4." error
}

for option in --ascending --descending; do
    test_expect_success "$option does not accept move" '
        refuses_sort_key "$option" move moved_from moved_to
    '

    test_expect_success "$option does not accept close" '
        refuses_sort_key "$option" close close_write close_nowrite
    '
done

test_done
