//! Shared byte ring for the bounded, single-burst comparison.
use super::*;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_wrap_keeps_the_exact_suffix_of_each_interleaved_seat() {
        let r = Ring::<8>::empty();
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        r.register(0, a).unwrap();
        r.register(1, b).unwrap();
        assert!(r.register(0, b).is_err());
        r.push(0, b"abc").unwrap();
        r.push(1, b"XYZ").unwrap();
        r.push(0, b"def").unwrap();
        let s = r.snapshot().unwrap();
        assert_eq!(s[0].birth, a);
        assert_eq!((s[0].read, s[0].pending), (6, 5));
        assert_eq!(s[0].digest, format!("{:x}", Sha256::digest(b"bcdef")));
        assert_eq!(s[0].notice.unwrap().evicted_to, 1);
        assert_eq!(s[1].birth, b);
        assert_eq!(s[1].digest, format!("{:x}", Sha256::digest(b"XYZ")));
        assert!(s[1].notice.is_none());
    }

    #[test]
    fn shared_late_publisher_cannot_overwrite_a_reused_slot() {
        let r = Ring::<8>::empty();
        r.register(0, Uuid::new_v4()).unwrap();
        r.register(1, Uuid::new_v4()).unwrap();
        let delayed = r.reserve(0, 4).unwrap();
        r.push(1, b"01234567").unwrap();
        assert_eq!(
            r.snapshot().err().unwrap().kind(),
            io::ErrorKind::WouldBlock
        );
        r.publish(delayed, b"late").unwrap();
        let s = r.snapshot().unwrap();
        assert_eq!(s[0].pending, 0);
        assert_eq!(s[0].notice.unwrap().evicted_to, 4);
        assert_eq!(s[1].digest, format!("{:x}", Sha256::digest(b"01234567")));
        assert_eq!(s[1].pending, 8);
    }

    #[test]
    fn shared_reader_does_not_certify_an_incomplete_generation() {
        let r = Ring::<8>::empty();
        r.register(0, Uuid::new_v4()).unwrap();
        r.push(0, b"abcdefgh").unwrap();
        r.data[4].store(0, std::sync::atomic::Ordering::Relaxed);
        assert!(r.snapshot().is_err());
    }
}
