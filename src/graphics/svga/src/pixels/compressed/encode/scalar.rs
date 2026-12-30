struct Fit {
    endpoints: [u8; 2],
    bits: u64,
    error: u32,
    // The largest fitting sum is 16 * 7 * 255, which fits in u16.
    sums: [u16; 5],
}

impl Fit {
    fn new(endpoints: [u8; 2], values: &[u8; 16], mask: u32) -> Self {
        if endpoints[0] > endpoints[1] {
            Self::new_mode::<true>(endpoints, values, mask)
        } else {
            Self::new_mode::<false>(endpoints, values, mask)
        }
    }

    fn new_mode<const SEVEN: bool>(endpoints: [u8; 2], values: &[u8; 16], mask: u32) -> Self {
        if mask == 0xffff {
            Self::new_mask::<SEVEN, true>(endpoints, values, mask)
        } else {
            Self::new_mask::<SEVEN, false>(endpoints, values, mask)
        }
    }

    fn new_mask<const SEVEN: bool, const FULL: bool>(
        endpoints: [u8; 2],
        values: &[u8; 16],
        mask: u32,
    ) -> Self {
        let [a, b] = endpoints.map(u16::from);
        // Ascending values keep palette setup independent of code tie handling.
        let palette = if SEVEN {
            [
                b,
                (a + 6 * b) / 7,
                (2 * a + 5 * b) / 7,
                (3 * a + 4 * b) / 7,
                (4 * a + 3 * b) / 7,
                (5 * a + 2 * b) / 7,
                (6 * a + b) / 7,
                a,
            ]
        } else {
            [
                0,
                a,
                (4 * a + b) / 5,
                (3 * a + 2 * b) / 5,
                (2 * a + 3 * b) / 5,
                (a + 4 * b) / 5,
                b,
                255,
            ]
        };
        let mut order = if SEVEN {
            [1u8, 7, 6, 5, 4, 3, 2, 0]
        } else {
            [6, 0, 2, 3, 4, 5, 1, 7]
        };
        if a.abs_diff(b) < if SEVEN { 7 } else { 5 } {
            for (value, code) in palette.iter().zip(&mut order) {
                *code = if *value == a {
                    0
                } else if *value == b {
                    1
                } else {
                    *code
                };
            }
        }
        if !SEVEN {
            if a == 0 {
                order[0] = 0;
            }
            if b == 255 {
                order[7] = 1;
            }
        }
        // Strict byte comparisons keep the upper boundary (256) representable.
        // Midpoints choose the lower code on ties, matching exhaustive search.
        let cutoffs: [u8; 7] = std::array::from_fn(|i| {
            ((palette[i] + palette[i + 1] + if order[i] <= order[i + 1] { 2 } else { 1 }) / 2 - 1)
                as u8
        });
        let mut fit = Self {
            endpoints,
            bits: 0,
            error: 0,
            sums: [0; 5],
        };
        let weights = if SEVEN {
            [7, 0, 6, 5, 4, 3, 2, 1]
        } else {
            [5, 0, 4, 3, 2, 1, 0, 0]
        };
        let entries: [u16; 8] = std::array::from_fn(|i| {
            let code = usize::from(order[i] & 7);
            palette[i] << 7 | weights[code] << 3 | u16::from(SEVEN || code < 6) << 6 | code as u16
        });
        let mut codes = [0u8; 16];
        let mut remaining = mask;
        let length = if FULL { 16 } else { mask.count_ones() as usize };
        for slot in 0..length {
            let i = if FULL {
                slot
            } else {
                let i = remaining.trailing_zeros() as usize;
                remaining &= remaining - 1;
                i
            };
            let value = values[i];
            let entry = if FULL {
                // A fixed selection tree lets LLVM vectorize all 16 pixels.
                let pair = |i: usize| {
                    if value > cutoffs[i] {
                        entries[i + 1]
                    } else {
                        entries[i]
                    }
                };
                let low = if value > cutoffs[1] { pair(2) } else { pair(0) };
                let high = if value > cutoffs[5] { pair(6) } else { pair(4) };
                if value > cutoffs[3] { high } else { low }
            } else {
                let mut at = usize::from(value > cutoffs[3]) * 4;
                at += usize::from(value > cutoffs[at + 1]) * 2;
                entries[at + usize::from(value > cutoffs[at])]
            };
            let index = entry & 7;
            let distance = value as i32 - i32::from(entry >> 7);
            fit.error += (distance * distance) as u32;
            if FULL {
                codes[i] = index as u8;
            } else {
                fit.bits |= u64::from(index) << (3 * i);
            }
            let active = (entry >> 6) & 1;
            let weight = (entry >> 3) & 7;
            fit.sums[0] += weight * weight;
            fit.sums[1] += weight;
            fit.sums[2] += weight * u16::from(value);
            fit.sums[3] += u16::from(value) * active;
            fit.sums[4] += active;
        }
        if FULL {
            // Compact eight byte lanes into 24 bits without widening each code.
            for (i, bytes) in codes.as_chunks::<8>().0.iter().enumerate() {
                let mut bits = u64::from_le_bytes(*bytes);
                bits = (bits | bits >> 5) & 0x003f_003f_003f_003f;
                bits = (bits | bits >> 10) & 0x0000_0fff_0000_0fff;
                bits = (bits | bits >> 20) & 0x00ff_ffff;
                fit.bits |= bits << (24 * i);
            }
        }
        fit
    }

    fn keep(&mut self, candidate: Self) {
        if candidate.error < self.error {
            *self = candidate;
        }
    }

    fn refine(&mut self, values: &[u8; 16], mask: u32) {
        for _ in 0..4 {
            if self.error == 0 {
                return;
            }
            let seven = self.endpoints[0] > self.endpoints[1];
            let steps = if seven { 7 } else { 5 };
            // Cancel the common steps² factor in the endpoint solve; all reduced
            // numerators fit in i32. Integer division rounds ties upward.
            let [aa, sum_a, x, sum, count] = self.sums.map(i32::from);
            let determinant = count * aa - sum_a * sum_a;
            if determinant <= 0 {
                break;
            }
            let mut endpoints = [
                (steps * count - sum_a) * x - (steps * sum_a - aa) * sum,
                aa * sum - sum_a * x,
            ]
            .map(|v| ((v.max(0) + determinant / 2) / determinant).min(255) as u8);
            endpoints.sort();
            if seven {
                endpoints.reverse();
            }
            if endpoints == self.endpoints {
                break;
            }
            let previous = self.error;
            let candidate = Self::new(endpoints, values, mask);
            // Unchanged statistics and palette mode repeat the same solve.
            let converged = candidate.sums == self.sums && (!seven || endpoints[0] != endpoints[1]);
            self.keep(candidate);
            if self.error == previous || converged {
                break;
            }
        }
    }

    fn bytes(self) -> [u8; 8] {
        let mut bytes = [0; 8];
        bytes[..2].copy_from_slice(&self.endpoints);
        bytes[2..].copy_from_slice(&self.bits.to_le_bytes()[..6]);
        bytes
    }
}

pub(super) fn block(values: [u8; 16], mask: u32) -> [u8; 8] {
    let (low, high) = if mask == 0xffff {
        (*values.iter().min().unwrap(), *values.iter().max().unwrap())
    } else {
        values
            .iter()
            .enumerate()
            .filter(|(i, _)| mask & (1 << i) != 0)
            .fold((255, 0), |(low, high), (_, &v)| (low.min(v), high.max(v)))
    };
    if low == high {
        return [low, low, 0, 0, 0, 0, 0, 0];
    }
    let mut best = Fit::new([high, low], &values, mask);
    best.refine(&values, mask);
    if best.error == 0 {
        return best.bytes();
    }
    let (inner_low, inner_high) = if low != 0 && high != 255 {
        (low, high)
    } else if mask == 0xffff {
        (
            values
                .iter()
                .map(|&v| if v == 0 { 255 } else { v })
                .min()
                .unwrap(),
            values
                .iter()
                .map(|&v| if v == 255 { 0 } else { v })
                .max()
                .unwrap(),
        )
    } else {
        values
            .iter()
            .enumerate()
            .filter(|&(i, &v)| mask & (1 << i) != 0 && v != 0 && v != 255)
            .fold((255, 0), |(low, high), (_, &v)| (low.min(v), high.max(v)))
    };
    let mut six = Fit::new([inner_low, inner_high], &values, mask);
    six.refine(&values, mask);
    best.keep(six);
    best.bytes()
}
