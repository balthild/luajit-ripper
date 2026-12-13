//! A seeded generator, for drawing a sample.
//!
//! Picking a few dumps out of a corpus is not a security decision, so a small
//! generator with no state to speak of is enough. SplitMix64 is the obvious fit:
//! each step adds a constant and then avalanches it, which is what keeps
//! neighbouring seeds unrelated.

/// A SplitMix64 generator.
///
/// The sequence is fixed by the seed, so a run that reports its seed can be
/// repeated.
pub struct Rng(u64);

impl Rng {
    /// A generator whose sequence is the one `seed` names.
    pub fn new(seed: u64) -> Self {
        Rng(seed)
    }

    /// The next value of the sequence.
    pub fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut value = self.0;
        value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        value ^ (value >> 31)
    }

    /// A value below `bound`, which has to be positive.
    pub fn below(&mut self, bound: usize) -> usize {
        (self.next() % bound as u64) as usize
    }
}
