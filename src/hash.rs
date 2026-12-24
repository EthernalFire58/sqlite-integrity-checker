//! A fast hash for comparing values. Not designed to resist deliberate collisions.

/// Arbitrary odd constants (digits of pi).
const K: [u64; 3] = [0x243f_6a88_85a3_08d3, 0x1319_8a2e_0370_7345, 0xa409_3822_299f_31d1];

#[inline]
fn fold(a: u64, b: u64) -> u64 {
    let r = u128::from(a) * u128::from(b);
    r as u64 ^ (r >> 64) as u64
}

#[derive(Clone)]
pub struct Hash(u64);

impl Hash {
    #[inline]
    pub fn new() -> Hash {
        Hash(K[2])
    }

    #[inline]
    pub fn int(&mut self, tag: u64, x: u64) {
        self.0 = fold(self.0 ^ x, K[0] ^ tag).wrapping_add(tag);
    }

    #[inline]
    pub fn bytes(&mut self, tag: u64, b: &[u8]) {
        // The length keeps adjacent values apart.
        self.int(tag, b.len() as u64);
        let (pairs, rest) = b.as_chunks::<16>();
        for p in pairs {
            let x = u128::from_le_bytes(*p);
            self.0 = fold(self.0 ^ x as u64, (x >> 64) as u64 ^ K[1]).wrapping_add(self.0.rotate_left(23));
        }
        if !rest.is_empty() {
            let mut last = [0; 16];
            last[..rest.len()].copy_from_slice(rest);
            let x = u128::from_le_bytes(last);
            self.0 = fold(self.0 ^ x as u64, (x >> 64) as u64 ^ K[1]).wrapping_add(self.0.rotate_left(23));
        }
    }

    #[inline]
    pub fn finish(&self) -> u64 {
        fold(self.0 ^ K[1], K[0])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn similar_inputs_do_not_collide() {
        let mut seen = HashSet::new();
        let mut high = HashSet::new();
        let mut add = |f: &dyn Fn(&mut Hash)| {
            let mut h = Hash::new();
            f(&mut h);
            high.insert(h.finish() >> 44);
            assert!(seen.insert(h.finish()));
        };
        for i in 1..=100_000u64 {
            add(&|h| h.int(1, i));
            add(&|h| h.int(1, i << 40));
            add(&|h| h.int(2, i));
            add(&|h| h.bytes(3, format!("row number {i}").as_bytes()));
            add(&|h| {
                h.int(1, i);
                h.int(1, i + 1);
            });
        }
        for n in 0..100 {
            // Same content, different length; single bits at every position.
            add(&|h| h.bytes(3, &vec![0; n]));
            for bit in 0..n * 8 {
                let mut v = vec![0u8; n];
                v[bit / 8] |= 1 << (bit % 8);
                add(&|h| h.bytes(3, &v));
            }
        }
        // 539,700 values over 2^20 slots leave about 40% of them used.
        assert!((400_000..450_000).contains(&high.len()), "{}", high.len());
    }

    #[test]
    fn boundaries_between_values_matter() {
        let h = |v: &[&[u8]]| {
            let mut h = Hash::new();
            v.iter().for_each(|b| h.bytes(3, b));
            h.finish()
        };
        assert_ne!(h(&[b"ab", b"c"]), h(&[b"a", b"bc"]));
        assert_ne!(h(&[b"", b"a"]), h(&[b"a", b""]));
    }
}
