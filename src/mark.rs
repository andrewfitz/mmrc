//! Marks: what only a holder of a blob's bytes knows of it. A blob's digest is the first 32
//! bytes of its BLAKE3 output, its [`Mark`] the next 32: the pass that gives the one gives the
//! other, and the digest alone does not give the mark. Marks stay on this machine; what proves
//! a blob held to another machine is derived from its mark ([`crate::remote::basis::Prover`]).

use crate::Digest;
use std::collections::{HashMap, VecDeque};
use std::sync::{LazyLock, Mutex, MutexGuard};

/// Bytes 32 to 64 of a blob's BLAKE3 output.
pub type Mark = [u8; 32];

/// Most marks remembered; the oldest go first.
pub const MARKS_MAX: usize = 1 << 17;

#[derive(Default)]
struct Marks {
    known: HashMap<Digest, Mark>,
    order: VecDeque<Digest>,
}

impl Marks {
    fn insert(&mut self, d: Digest, m: Mark, most: usize) {
        if self.known.insert(d, m).is_none() {
            self.order.push_back(d);
        }
        while self.order.len() > most {
            if let Some(old) = self.order.pop_front() {
                self.known.remove(&old);
            }
        }
    }
}

static MARKS: LazyLock<Mutex<Marks>> = LazyLock::new(Mutex::default);

fn marks() -> MutexGuard<'static, Marks> {
    MARKS.lock().unwrap_or_else(|p| p.into_inner())
}

/// The digest of the bytes hashed into `h`, their mark remembered.
pub fn digest(h: &blake3::Hasher) -> Digest {
    digest_of(h.finalize_xof())
}

/// The digest `out` starts with (the output for a blob's bytes), its mark remembered.
pub fn digest_of(out: blake3::OutputReader) -> Digest {
    both(out).0
}

/// The digest and the mark `out` starts with, remembered.
pub fn both(mut out: blake3::OutputReader) -> (Digest, Mark) {
    let (mut d, mut m) = (Digest::default(), Mark::default());
    out.fill(&mut d);
    out.fill(&mut m);
    marks().insert(d, m, MARKS_MAX);
    (d, m)
}

/// The mark of blob `d`, if its bytes were hashed here lately.
pub fn known(d: &Digest) -> Option<Mark> {
    marks().known.get(d).copied()
}

/// Forget every mark, as a daemon that just started.
#[cfg(any(test, feature = "test-hooks"))]
pub fn forget_all() {
    *marks() = Marks::default();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mark_comes_with_the_digest() {
        let mut h = blake3::Hasher::new();
        h.update(b"some bytes of a blob");
        let d = digest(&h);
        assert_eq!(d, *blake3::hash(b"some bytes of a blob").as_bytes());
        let mut all = [0u8; 64];
        h.finalize_xof().fill(&mut all);
        assert_eq!(both(h.finalize_xof()).1[..], all[32..]);
        assert_eq!(known(&[9; 32]), None);
    }

    #[test]
    fn the_oldest_marks_go_first() {
        let mut m = Marks::default();
        for i in 0..5u8 {
            m.insert([i; 32], [i; 32], 3);
        }
        m.insert([4; 32], [4; 32], 3);
        assert_eq!(m.known.len(), 3);
        assert!(!m.known.contains_key(&[1; 32]) && m.known.contains_key(&[2; 32]));
    }
}
