# A smaller chunk where the free space is in pieces

## Status

Parked, 2026-12-31: not built further. Not merged.

A file takes the chunk size the free space can give when its first chunk is
stored or it is written anew (`Fs::chunk_shift_for`): the size it asks for
where there are places, not below 16 KiB unless there are none, then 4 KiB.
It is for writes refused because no run of 32 blocks is free while much of the
drive is.

**Left to do.** Take master in (287 commits behind when parked, with
conflicts); get the tests green (they failed on 154d3571 and were not run on
51cd0f18); a test for the second count of needs in `commit_as`; say in the
design what the factor 2 in `enough` costs; a review.

**Numbers.** The year simulation on the same tree without the change (run
52905534440) and with it (run 52911540205, cancelled before its last line), a
database written in place in chunks of 4 KiB. Files refused:

| Drive | Full | without | with |
| --- | --- | --- | --- |
| 1 GiB | 50% | 13.1% | 5.3% |
| 4 GiB | 50% | 13.5% | 4.7% |
| 4 GiB, day 179 | 95% | 76% | 95% |

**A regression that is not explained.** At 95% full it is much worse with the
change, for the database's own writes too: 4 GiB at day 179, 45% refused
without and 95% with. 1 GiB at day 364, 44,796 of 61,938 without and 60,250
with.

Without such a database nothing was refused at 50% to 80% full, with or
without the change.

**Caveats.** These are simulations only, on a tree that also held the guard on
the number of free runs, which is not on master. It was not checked that any
program asks for 4 KiB chunks.
