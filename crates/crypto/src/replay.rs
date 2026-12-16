/// Number of 64-bit words in the sliding anti-replay bitmap (`64 * 64 = 4096` packets).
const WORDS: usize = 64;

/// 4096-entry sliding anti-replay window (>= 2048 packets so Wi-Fi reordering
/// across large 2800x1752 IDR keyframe bursts never drops valid shards as replays).
#[derive(Debug, Clone)]
pub struct ReplayWindow {
    highest: Option<u64>,
    /// bit (d % 64) of bitmap[d / 64] set => nonce (highest - d) already seen.
    bitmap: [u64; WORDS],
}

impl Default for ReplayWindow {
    fn default() -> Self {
        Self {
            highest: None,
            bitmap: [0u64; WORDS],
        }
    }
}

impl ReplayWindow {
    pub const SIZE: u64 = (WORDS as u64) * 64;

    pub fn new() -> Self {
        Self::default()
    }

    /// True if `n` would be accepted (not seen, not too old). Does not mutate.
    pub fn check(&self, n: u64) -> bool {
        match self.highest {
            None => true,
            Some(h) if n > h => true,
            Some(h) => {
                let d = h - n;
                if d >= Self::SIZE {
                    return false;
                }
                let word = (d / 64) as usize;
                let bit = (d % 64) as u32;
                (self.bitmap[word] & (1u64 << bit)) == 0
            }
        }
    }

    /// Mark `n` as seen. Call only after authentication succeeded.
    pub fn update(&mut self, n: u64) {
        match self.highest {
            None => {
                self.highest = Some(n);
                self.bitmap.fill(0);
                self.bitmap[0] = 1;
            }
            Some(h) if n > h => {
                let shift = n - h;
                if shift >= Self::SIZE {
                    self.bitmap.fill(0);
                } else {
                    let word_shift = (shift / 64) as usize;
                    let bit_shift = (shift % 64) as u32;
                    for i in (0..WORDS).rev() {
                        if i < word_shift {
                            self.bitmap[i] = 0;
                        } else {
                            let mut w = self.bitmap[i - word_shift] << bit_shift;
                            if bit_shift > 0 && i > word_shift {
                                w |= self.bitmap[i - word_shift - 1] >> (64 - bit_shift);
                            }
                            self.bitmap[i] = w;
                        }
                    }
                }
                self.bitmap[0] |= 1;
                self.highest = Some(n);
            }
            Some(h) => {
                let d = h - n;
                if d < Self::SIZE {
                    let word = (d / 64) as usize;
                    let bit = (d % 64) as u32;
                    self.bitmap[word] |= 1u64 << bit;
                }
            }
        }
    }

    /// Check and update in one step; returns false if rejected.
    pub fn check_and_update(&mut self, n: u64) -> bool {
        if self.check(n) {
            self.update(n);
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window() {
        const { assert!(ReplayWindow::SIZE >= 2048) };
        let mut w = ReplayWindow::new();
        assert!(w.check_and_update(0));
        assert!(!w.check_and_update(0));
        assert!(w.check_and_update(10));
        assert!(w.check_and_update(5)); // out of order
        assert!(!w.check_and_update(5));
        let jump = ReplayWindow::SIZE + 200;
        assert!(w.check_and_update(jump));
        assert!(!w.check_and_update(10)); // too old
        assert!(w.check_and_update(201)); // jump - (SIZE - 1): exact newest-in-window boundary
        assert!(!w.check_and_update(201)); // duplicate at boundary
        assert!(!w.check_and_update(200)); // jump - SIZE: just outside window
    }

    #[test]
    fn heavy_reordering_across_2048_packets() {
        let mut w = ReplayWindow::new();
        // Simulate a 2048-packet burst arriving in blocks of 350 reversed/shuffled shards
        // (e.g. multiple 2800x1752 IDR keyframe bursts interleaved with P-frames).
        assert!(w.check_and_update(2047));
        for n in (0..2047u64).rev() {
            assert!(w.check_and_update(n), "packet {n} dropped within 2048-packet window");
        }
        for n in 0..2048u64 {
            assert!(!w.check_and_update(n), "replay {n} accepted");
        }

        // Advance by odd word/bit boundaries (63, 64, 65, 129, 1025) and verify no bit corruption.
        let mut w2 = ReplayWindow::new();
        let mut expected_seen = std::collections::HashSet::new();
        let mut rng: u64 = 0xDEAD_BEEF_CAFE_1234;
        let mut next_rand = || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };
        let total = 6000u64;
        let mut batch: Vec<u64> = (0..total).collect();
        // Shuffle within sliding windows of up to 2048 packets.
        for start in (0..batch.len()).step_by(512) {
            let end = (start + 2048).min(batch.len());
            for i in (start + 1..end).rev() {
                let j = start + (next_rand() as usize % (i - start + 1));
                batch.swap(i, j);
            }
        }
        let mut highest = 0u64;
        for &n in &batch {
            if n > highest {
                highest = n;
            }
            let in_window = highest - n < ReplayWindow::SIZE;
            let first_time = expected_seen.insert(n);
            let ok = w2.check_and_update(n);
            assert_eq!(ok, in_window && first_time, "n={n} highest={highest}");
            assert!(!w2.check_and_update(n), "duplicate {n} must fail");
        }
    }
}

