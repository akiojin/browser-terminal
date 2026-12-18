//! In-memory, unpersisted output (BT-003 FR-87..89).
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seat_and_area_limits_drop_only_the_oldest_unsaved_bytes() {
        let mut m = Memory::with_limits(6, 8);
        let (a, b) = ([1; 16], [2; 16]);
        m.push(a, b"abcd");
        m.push(b, b"ABC");
        m.push(a, b"efg");
        assert_eq!(m.lost(a), 2);
        assert_eq!(m.read(a, 0, 100), Err(Gap { from: 0, to: 2 }));
        assert_eq!(m.read(a, 2, 100).unwrap(), b"cdefg");
        assert_eq!(m.read(b, 0, 2).unwrap(), b"AB");
        assert!(!m.release(b, 4));
        assert!(m.release(b, 2));
        m.push(b, b"DE");
        assert_eq!(m.lost(b), 0);
        assert_eq!(m.read(b, 2, 100).unwrap(), b"CDE");
        m.push(a, b"0123456789");
        assert_eq!(m.read(a, 11, 100).unwrap(), b"456789");
        assert_eq!(m.lost(a), 11);
        assert_eq!(m.lost(b), 1);
        assert_eq!(m.read(b, 3, 100).unwrap(), b"DE");
        assert!(!m.release(a, 1));
        assert!(!m.release([3; 16], 0));
    }

    #[test]
    fn restart_after_half_an_image_does_not_reissue_the_previous_reference() {
        use base64::{engine::general_purpose::STANDARD, Engine};
        let png = include_bytes!("../../../assets/tray-icon.png");
        let osc = format!("\x1b]1337;File=inline=1:{}\x07", STANDARD.encode(png));
        let id = [7; 16];
        let mut reader = Decoder::new(id, 1 << 42);
        reader.feed(0, osc.as_bytes()).unwrap();
        let before = reader.checkpoint().unwrap();
        let bytes = format!("{osc}end");
        reader.feed(before.raw, &bytes.as_bytes()[..40]).unwrap();
        assert!(reader.checkpoint().is_none());
        let mut after = Decoder::resume(id, &before).unwrap();
        assert!(after.feed(0, bytes.as_bytes()).is_err());
        after.feed(before.raw, bytes.as_bytes()).unwrap();
        let end = after.checkpoint().unwrap();
        assert_eq!(end.last_id, before.last_id + 1);
        assert_eq!(end.raw, before.raw + bytes.len() as u64);
        assert_eq!(end.out, 2 * before.out + 3);
        assert!(end.tail.ends_with(b"end"));
        assert!(end.tail.starts_with(&before.tail));
        assert!(after.image(before.last_id).is_none());
        assert_eq!(after.image(end.last_id).unwrap(), png);
    }

    #[test]
    fn checkpoints_reject_unknown_versions_wrong_birth_and_unverifiable_history() {
        let birth = [5; 16];
        let mut d = Decoder::new(birth, 1 << 42);
        d.feed(0, &vec![b'a'; 70000]).unwrap();
        let p = d.checkpoint().unwrap();
        assert_eq!(p.tail.len(), 65536);
        assert!(Decoder::resume([6; 16], &p).is_err());
        for tamper in 0..5 {
            let mut bad = p.clone();
            match tamper {
                0 => bad.version += 1,
                1 => bad.tail[0] ^= 1,
                2 => bad.out += 1,
                3 => bad.raw += 1,
                _ => bad.last_id += 1,
            }
            assert!(Decoder::resume(birth, &bad).is_err());
        }
        let mut next = Decoder::resume(birth, &p).unwrap();
        next.feed(p.raw, b"abc").unwrap();
        let q = next.checkpoint().unwrap();
        assert_eq!(q.suffix(&p).unwrap(), b"abc");
        assert!(p.suffix(&q).is_err());
        assert_eq!(q.suffix(&q).unwrap(), b"");
        let mut other = Decoder::new(birth, 1 << 42);
        other.feed(0, &vec![b'b'; 70001]).unwrap();
        assert!(other.checkpoint().unwrap().suffix(&p).is_err());
    }
}
