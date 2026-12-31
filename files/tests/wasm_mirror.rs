//! The numbers the WebAssembly runner speaks to the file service with (`wasm/runner/src/fileproto.rs`, written out because the
//! outside-code workspaces do not take this crate) are the protocol's own.
use nacre_files::proto;

#[path = "../../wasm/runner/src/fileproto.rs"]
mod mirror;

#[test]
fn the_numbers_are_the_protocols() {
    assert_eq!(mirror::VERSION, proto::VERSION);
    assert_eq!(mirror::BUFFER, proto::BUFFER);
    assert_eq!(mirror::ENTRY_BYTES, proto::ENTRY_BYTES);
    assert_eq!(mirror::ENTRY_ROOM, proto::ENTRY_ROOM);
    use proto::op;
    assert_eq!(
        [mirror::op::OPEN, mirror::op::LOOKUP, mirror::op::CREATE, mirror::op::REMOVE, mirror::op::RENAME, mirror::op::STAT],
        [op::OPEN, op::LOOKUP, op::CREATE, op::REMOVE, op::RENAME, op::STAT]
    );
    assert_eq!(
        [mirror::op::READ, mirror::op::WRITE, mirror::op::APPEND, mirror::op::TRUNCATE, mirror::op::RELEASE, mirror::op::SYNC, mirror::op::LIST_STAT],
        [op::READ, op::WRITE, op::APPEND, op::TRUNCATE, op::RELEASE, op::SYNC, op::LIST_STAT]
    );
    use proto::status as s;
    assert_eq!(
        [mirror::status::OK, mirror::status::INVALID, mirror::status::DENIED, mirror::status::NOT_FOUND, mirror::status::EXISTS, mirror::status::NOT_DIR],
        [s::OK, s::INVALID, s::DENIED, s::NOT_FOUND, s::EXISTS, s::NOT_DIR]
    );
    assert_eq!(
        [mirror::status::IS_DIR, mirror::status::NOT_EMPTY, mirror::status::BAD_NAME, mirror::status::TOO_LARGE, mirror::status::NO_SPACE, mirror::status::CONFLICT],
        [s::IS_DIR, s::NOT_EMPTY, s::BAD_NAME, s::TOO_LARGE, s::NO_SPACE, s::CONFLICT]
    );
    assert_eq!(
        [mirror::status::FULL, mirror::status::REMOVED, mirror::status::NEVER_PURGE, mirror::status::READ_ONLY, mirror::status::NO_SESSION, mirror::status::BAD_HANDLE, mirror::status::LATER],
        [s::FULL, s::REMOVED, s::NEVER_PURGE, s::READ_ONLY, s::NO_SESSION, s::BAD_HANDLE, s::LATER]
    );
    assert_eq!([mirror::op::BEGIN, mirror::op::COMMIT, mirror::op::ABORT], [op::BEGIN, op::COMMIT, op::ABORT]);
    assert_eq!(mirror::status::LOST, s::LOST);
    assert_eq!([mirror::kind::FILE, mirror::kind::DIR], [proto::kind::FILE, proto::kind::DIR]);
}

#[test]
fn an_entry_is_read_as_the_protocol_reads_it() {
    let mut bytes = vec![0u8; proto::ENTRY_BYTES];
    bytes[0] = proto::status::OK as u8;
    bytes[1] = proto::kind::DIR as u8;
    bytes[3] = 3;
    bytes.extend_from_slice(b"abc");
    bytes.extend_from_slice(&[7u8; 5]);
    let (theirs, rest) = proto::listed(&bytes).unwrap();
    let (ours, ours_rest) = mirror::listed(&bytes).unwrap();
    assert_eq!((ours.name, ours.state, ours.kind), (theirs.name, theirs.state, theirs.kind));
    assert_eq!(ours_rest, rest);
    assert!(mirror::listed(&bytes[..proto::ENTRY_BYTES + 2]).is_none() && proto::listed(&bytes[..proto::ENTRY_BYTES + 2]).is_none());
}
