use super::{INITIAL_SLOTS, TransientArena};

#[test]
fn consecutive_writes_return_disjoint_ranges_with_exact_window_size() {
    let max_size = 16;
    let mut arena = TransientArena::new(max_size);

    let Ok(first) = arena.write::<_, !>(|buf| {
        assert_eq!(buf.len(), max_size);
        buf[..5].copy_from_slice(b"first");
        Ok(5)
    });
    let Ok(second) = arena.write::<_, !>(|buf| {
        assert_eq!(buf.len(), max_size);
        buf[..6].copy_from_slice(b"second");
        Ok(6)
    });

    assert_eq!(first, 0..5);
    assert_eq!(second, 5..11);
    assert_eq!(arena.slice(first), b"first");
    assert_eq!(arena.slice(second), b"second");
    assert_eq!(arena.slice(0..11), b"firstsecond");
}

#[test]
fn failed_write_leaves_cursor_unchanged() {
    let max_size = 16;
    let mut arena = TransientArena::new(max_size);

    let Ok(first) = arena.write::<_, !>(|buf| {
        buf[..5].copy_from_slice(b"first");
        Ok(5)
    });

    let err = arena.write(|buf| {
        assert_eq!(buf.len(), max_size);
        buf[..4].copy_from_slice(b"junk");
        Err("boom")
    });
    assert_eq!(err, Err("boom"));

    let Ok(next) = arena.write::<_, !>(|buf| {
        assert_eq!(buf.len(), max_size);
        buf[..5].copy_from_slice(b"clean");
        Ok(5)
    });

    assert_eq!(first, 0..5);
    assert_eq!(next, 5..10);
    assert_eq!(arena.slice(first), b"first");
    assert_eq!(arena.slice(next), b"clean");
}

#[test]
fn grows_past_initial_capacity_without_invalidating_earlier_ranges() {
    let max_size = 16;
    let mut arena = TransientArena::new(max_size);
    let mut ranges = Vec::new();

    for i in 0..(INITIAL_SLOTS + 3) {
        let byte = b'a' + u8::try_from(i).unwrap();
        let Ok(range) = arena.write::<_, !>(|buf| {
            assert_eq!(buf.len(), max_size);
            buf.fill(byte);
            Ok(max_size)
        });
        ranges.push((range, byte));
    }

    assert!(arena.buf.len() >= (INITIAL_SLOTS + 3) * max_size);
    for (range, byte) in ranges {
        assert_eq!(arena.slice(range), vec![byte; max_size].as_slice());
    }
}

#[test]
fn reset_rewinds_cursor_while_retaining_capacity() {
    let max_size = 16;
    let mut arena = TransientArena::new(max_size);

    for _ in 0..(INITIAL_SLOTS + 2) {
        let Ok(_) = arena.write::<_, !>(|buf| {
            buf.fill(b'x');
            Ok(max_size)
        });
    }
    let capacity_before = arena.buf.capacity();

    arena.reset();

    let Ok(range) = arena.write::<_, !>(|buf| {
        assert_eq!(buf.len(), max_size);
        buf[..5].copy_from_slice(b"fresh");
        Ok(5)
    });

    assert_eq!(range, 0..5);
    assert_eq!(arena.slice(range), b"fresh");
    assert_eq!(arena.buf.capacity(), capacity_before);
}
