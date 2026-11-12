use super::ScratchBuffer;

#[cfg(debug_assertions)]
#[test]
#[should_panic(expected = "scratch")]
fn write_while_dirty_panics() {
    let mut scratch = ScratchBuffer::new(16);
    let len = scratch
        .write::<_, ()>(|buf| {
            buf[..5].copy_from_slice(b"first");
            Ok(5)
        })
        .unwrap();
    assert_eq!(len, 5);

    // No mark_clean() between writes - second write must panic in debug builds.
    let _ = scratch.write::<_, ()>(|buf| {
        buf[..6].copy_from_slice(b"second");
        Ok(6)
    });
}

#[test]
fn mark_clean_allows_subsequent_write() {
    let mut scratch = ScratchBuffer::new(16);
    let len = scratch
        .write::<_, ()>(|buf| {
            buf[..5].copy_from_slice(b"first");
            Ok(5)
        })
        .unwrap();
    assert_eq!(len, 5);
    assert_eq!(&scratch.as_slice()[..len], b"first");

    scratch.mark_clean();

    let len = scratch
        .write::<_, ()>(|buf| {
            buf[..6].copy_from_slice(b"second");
            Ok(6)
        })
        .unwrap();
    assert_eq!(len, 6);
    assert_eq!(&scratch.as_slice()[..len], b"second");
}

#[test]
fn failed_write_leaves_buffer_clean() {
    let mut scratch = ScratchBuffer::new(16);
    let err = scratch.write(|buf| {
        buf[..4].copy_from_slice(b"junk");
        Err("boom")
    });
    assert_eq!(err, Err("boom"));

    // Failed write leaves dirty clear, so the next write succeeds without mark_clean().
    let len = scratch
        .write::<_, ()>(|buf| {
            buf[..5].copy_from_slice(b"clean");
            Ok(5)
        })
        .unwrap();
    assert_eq!(len, 5);
    assert_eq!(&scratch.as_slice()[..len], b"clean");
}
