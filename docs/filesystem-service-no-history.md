# Setting `NO_HISTORY` on a file that exists

**Withdrawn, 2027-01-02.** It rested on format version 2, whose code is gone with
stage S1 of `docs/design-strands.md`; the format that takes its place keeps the mark
fixed when a file is made. What the owner asked for (12v.4) is line 2 of 10.2 there.
The format's text is `git show 2002ee88:docs/filesystem-format.md`, section 14. What
follows is as it was accepted.

Status: **accepted**, 2026-12-18. `docs/filesystem-service.md` is not
edited by this acceptance. Its request table, its status codes and its
section 5.1 stay as they are until a later commit adds the operation.
Until that commit, label 25 is not part of the protocol, and
`user/src/bin/files.rs` does not grow a request for it.

The format is accepted. `docs/filesystem-format.md` 14.6 is the rule for
what the pool does, and 14.8 says the request belongs in the service
note. This is that request. The engine in `nacre-fs` already implements
14.6 (`Fs::set_no_history`). The service does not call it.

## 1. The operation

Label **25**, `SET_NO_HISTORY`. The next number after `RETAIN` (24). It
does not reuse 14, which is `SET_NEVER_PURGE`.

| Words in | Buffer in | Words out | Buffer out |
|---|---|---|---|
| file, txn, 0, 0 | nothing | –, –, commit, generation | nothing |

`DURABLE` (bit 8) means what it means for every other changing request
(`docs/filesystem-service.md` section 6): the answer waits for the
checkpoint. The 20 ms gap applies to that checkpoint and to no other
part of this request.

Word `c` and word `d` are zero. Any other value is `INVALID` and nothing
is written. Clearing the mark is not defined (format 14.6), so there is
no "1 or 0" word of the kind `SET_NEVER_PURGE` has.

The buffer is empty. How many bytes the request brings is 0, from the
label and the words (`proto::input_len`). A request that claims more
than that answers `TOO_LARGE` and nothing is read. The service still
copies only its own memory, once, as section 5 of the accepted note.

## 2. What the client sees

The checks are the ones `SET_NEVER_PURGE` already runs, then the engine.

- The handle is this session's, or `BAD_HANDLE`.
- A handle fixed at a commit that has been dropped: `DROPPED`.
- The object is gone: `REMOVED`.
- The handle is a folder: `IS_DIR`.
- The handle lacks `WRITE`: `DENIED`. A handle fixed at a commit has no
  changing right (`open_at` strips it), so it is `DENIED` here.
- The pool is read-only: `READ_ONLY`.
- The pool's root is not version 2: `INVALID`, and nothing is written.
  That is the engine's `InvalidArgument`, which the service already maps
  to `INVALID`. The F3 pool is version 1, so a service that implemented
  this label on today's pool would answer `INVALID` for every file.
  This proposal does not convert that pool and does not format it as
  version 2.
- The current record already has the mark: `OK`, and the engine changes
  nothing. An atomic request then takes the empty-commit path the
  service already has: no new version. A `DURABLE` request still
  checkpoints, because an empty durable commit already does.
- Otherwise the request is one change. Transaction 0 commits inside the
  request. A named transaction keeps the change until `COMMIT` or
  `ABORT`. A refusal leaves that transaction open and unchanged. The
  commit word and the generation are the ones every changing request
  answers.

The rights are `WRITE` only. `ADMIN` is not required. `HISTORY` is not
required to set the mark, and a client without `HISTORY` still cannot
call `VERSIONS` or `OPEN_AT`.

Setting the mark is one checkpoint in the engine (format 14.7). The
service does not split it across requests. The overlay of the
transaction is the new record and, if the bytes were inline, the spill
of at most the inline limit. The past content is removed when that
transaction commits, not while the request is still only an overlay, so
the session's item and byte limits (section 8 of the accepted note) see
that one record and that spill. A long history does not by itself
answer `FULL`. It can make the one commit slow. That is the same shape
as any other single commit on this one thread (F-22).

What the checkpoint does is format 14.6, not a second statement of it:
a new current version with the flag, current bytes stored as a chunk
run, `INLINE` clear, past content and every `0A` item of the file gone
including a past `NEVER_PURGE` version's bytes, past records and
attributes kept, key `08` written and never removed, stubs not
rewritten, object ids not reused.

## 3. What a later read answers

This is the part a client can observe, and it is where a file that
gains the mark differs from a file born with it. The accepted note's
section 5.1 ("`OPEN_AT` and `VERSIONS` of an older form answer
`NO_HISTORY`") stays true for a file **born** with the mark, because
every stub of that file carries the flag. It is not true of a stub
written before the mark was set. Format 14.6 leaves that stub in place.

| Request | File born with the mark | Mark set later by label 25 |
|---|---|---|
| `STAT` on the current handle | size, and mark 1 | the current size, and mark 1 |
| `READ` on the current handle | the current bytes | the current bytes |
| `OPEN_AT` of an older commit | `NO_HISTORY` | succeeds. The stub has no flag |
| `READ` on that older handle | `NO_HISTORY` | `NO_HISTORY`. The size in `STAT` is still the stub's size. The stub's marks are still the stub's marks: `STAT` on that handle does not grow mark 1 |
| `VERSIONS` on the current handle | the current version only | the current version only |
| `VERSIONS` on that older handle | `NO_HISTORY` | `NO_HISTORY` |

The name in the old snapshot is still there. Attributes of the past
record are still stored. The accepted protocol has no attribute
request, so a client of this service does not read them until that
request exists. `READ` does not follow a content pointer for the older
name.

A second `SET_NO_HISTORY` is the already-set row of section 2.

## 4. What accepting this would edit

One row in the accepted note's request table:

| 25 | `SET_NO_HISTORY` | file, txn, 0, 0 | | –, –, commit, generation | |

And a replacement of the "No history (12p.2)" paragraph in its section
5.1: `CREATE` with mark 1 is unchanged; label 25 sets the mark on an
existing file when the pool is version 2; the two read columns of
section 3 above are what a client sees. The sentence that F3 does not
set the mark later comes out in that same commit, because it would be
false once the service did.

No status code is added. No other operation changes. `CREATE` with mark
1 stays the way a file is born with the mark.

## 5. Open questions

1. Section 2's `INVALID` for a version-1 pool. `UNSUPPORTED` would say
   "this service does not offer the operation" and `INVALID` says "the
   request does not apply". The engine returns `InvalidArgument` and
   the service maps that to `INVALID` today. A reader who wants
   `UNSUPPORTED` should say so before the row is added, because the
   accepted status table would not grow a new code either way.
2. Section 2's empty `DURABLE` request on a file that already has the
   mark. It checkpoints because every empty durable commit does. That
   is a checkpoint with no new version. Skipping it would be a special
   case the other no-op changes do not have.
3. Section 3 against format 14.6. In particular that `STAT` on the old
   handle does not show mark 1, while `READ` on it answers
   `NO_HISTORY`. A client that treats "no mark" as "the bytes are
   there" would be wrong about a stub the mark did not rewrite.
4. That one commit can free every past chunk of the file, including
   chunks a `NEVER_PURGE` version stored, and that this is what 14.6
   requires. The service note's `NEVER_PURGE` paragraph still describes
   the version-1 rule, in which a never-purge version pins its commit.
   Label 25 does not change that paragraph. On a version-2 pool the
   format's rule is the one that applies, and the accepted service
   note's version-1 sentence remains until the service actually opens
   a version-2 pool. This proposal does not pretend that it does.
