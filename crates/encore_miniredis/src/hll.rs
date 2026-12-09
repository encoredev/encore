/// HyperLogLog probabilistic cardinality estimator, filled and counted as
/// Redis's (`src/hyperloglog.c`) is, so that counts and PFADD's replies are
/// the same as Redis's.
///
/// Dense-only implementation with p=14 (16,384 registers).
const P: u32 = 14;
const M: usize = 1 << P; // 16384 registers
/// The bits of a hash left after the register index.
const Q: u32 = 64 - P;
/// The seed Redis hashes elements with.
const SEED: u64 = 0xadc83b19;
/// The estimator's constant, 1 / (2 ln 2).
const ALPHA_INF: f64 = 0.721_347_520_444_481_7;

/// MurmurHash64A, the hash Redis gives elements.
fn murmur64a(data: &[u8], seed: u64) -> u64 {
    const MUL: u64 = 0xc6a4a7935bd1e995;
    const R: u32 = 47;
    let mut h = seed ^ (data.len() as u64).wrapping_mul(MUL);
    let (blocks, tail) = data.as_chunks::<8>();
    for block in blocks {
        let mut k = u64::from_le_bytes(*block);
        k = k.wrapping_mul(MUL);
        k ^= k >> R;
        k = k.wrapping_mul(MUL);
        h ^= k;
        h = h.wrapping_mul(MUL);
    }
    if !tail.is_empty() {
        for (i, &byte) in tail.iter().enumerate() {
            h ^= (byte as u64) << (8 * i);
        }
        h = h.wrapping_mul(MUL);
    }
    h ^= h >> R;
    h = h.wrapping_mul(MUL);
    h ^= h >> R;
    h
}

/// The register `element` goes in, and the value it puts there: the low P
/// bits of its hash pick the register, and the value is one more than the
/// trailing zeros of the rest, at most Q + 1.
fn register_and_rank(element: &[u8]) -> (usize, u8) {
    let hash = murmur64a(element, SEED);
    let index = (hash & (M as u64 - 1)) as usize;
    let rest = (hash >> P) | (1 << Q);
    (index, rest.trailing_zeros() as u8 + 1)
}

/// Ertl's sigma, for the registers still at 0.
fn sigma(mut x: f64) -> f64 {
    if x == 1.0 {
        return f64::INFINITY;
    }
    let mut y = 1.0;
    let mut z = x;
    loop {
        x *= x;
        let previous = z;
        z += x * y;
        y += y;
        if z == previous {
            return z;
        }
    }
}

/// Ertl's tau, for the registers at their highest value.
fn tau(mut x: f64) -> f64 {
    if x == 0.0 || x == 1.0 {
        return 0.0;
    }
    let mut y = 1.0;
    let mut z = 1.0 - x;
    loop {
        x = x.sqrt();
        let previous = z;
        y *= 0.5;
        z -= (1.0 - x).powi(2) * y;
        if z == previous {
            return z / 3.0;
        }
    }
}

/// HyperLogLog probabilistic set cardinality estimator.
#[derive(Clone, Debug)]
pub struct HyperLogLog {
    registers: Vec<u8>,
}

impl Default for HyperLogLog {
    fn default() -> Self {
        Self::new()
    }
}

impl HyperLogLog {
    pub fn new() -> Self {
        HyperLogLog {
            registers: vec![0; M],
        }
    }

    /// Add an element. Returns true if the internal state changed
    /// (i.e., the approximated cardinality changed).
    pub fn add(&mut self, element: &[u8]) -> bool {
        let (index, rank) = register_and_rank(element);
        if rank > self.registers[index] {
            self.registers[index] = rank;
            true
        } else {
            false
        }
    }

    /// Estimate the cardinality (number of unique elements).
    pub fn count(&self) -> u64 {
        let m = M as f64;
        let mut histogram = [0u32; Q as usize + 2];
        for &register in &self.registers {
            histogram[register as usize] += 1;
        }
        let mut z = m * tau((m - histogram[Q as usize + 1] as f64) / m);
        for &registers in histogram[1..=Q as usize].iter().rev() {
            z += registers as f64;
            z *= 0.5;
        }
        z += m * sigma(histogram[0] as f64 / m);
        (ALPHA_INF * m * m / z).round() as u64
    }

    /// The registers, one byte each: all of the estimator's state.
    pub fn registers(&self) -> &[u8] {
        &self.registers
    }

    /// The estimator with `registers`, as [`Self::registers`] gave them, if
    /// there are as many as one has.
    pub fn from_registers(registers: Vec<u8>) -> Option<Self> {
        (registers.len() == M).then_some(HyperLogLog { registers })
    }

    /// Merge another HLL into this one (element-wise max of registers).
    pub fn merge(&mut self, other: &HyperLogLog) {
        for i in 0..M {
            if other.registers[i] > self.registers[i] {
                self.registers[i] = other.registers[i];
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_hll_empty() {
        let hll = HyperLogLog::new();
        assert_eq!(hll.count(), 0);
    }

    #[test]
    fn test_hll_add_single() {
        let mut hll = HyperLogLog::new();
        assert!(hll.add(b"hello"));
        assert!(!hll.add(b"hello")); // duplicate
        assert_eq!(hll.count(), 1);
    }

    #[test]
    fn test_hll_add_multiple() {
        let mut hll = HyperLogLog::new();
        for i in 0..100 {
            hll.add(format!("item-{}", i).as_bytes());
        }
        let count = hll.count();
        // Should be approximately 100 (within 10% for p=14)
        assert!((90..=110).contains(&count), "count was {}", count);
    }

    #[test]
    fn test_hll_duplicate_returns_false() {
        let mut hll = HyperLogLog::new();
        assert!(hll.add(b"a"));
        assert!(hll.add(b"b"));
        assert!(!hll.add(b"a")); // already added
        assert!(!hll.add(b"b")); // already added
    }

    #[test]
    fn test_hll_merge() {
        let mut hll1 = HyperLogLog::new();
        let mut hll2 = HyperLogLog::new();

        for i in 0..50 {
            hll1.add(format!("item-{}", i).as_bytes());
        }
        for i in 50..100 {
            hll2.add(format!("item-{}", i).as_bytes());
        }

        hll1.merge(&hll2);
        let count = hll1.count();
        // Should be approximately 100
        assert!((90..=110).contains(&count), "count was {}", count);
    }

    #[test]
    fn test_hll_merge_overlap() {
        let mut hll1 = HyperLogLog::new();
        let mut hll2 = HyperLogLog::new();

        // Add same elements to both
        for i in 0..50 {
            hll1.add(format!("item-{}", i).as_bytes());
            hll2.add(format!("item-{}", i).as_bytes());
        }

        hll1.merge(&hll2);
        let count = hll1.count();
        // Should still be approximately 50
        assert!((45..=55).contains(&count), "count was {}", count);
    }

    #[test]
    fn test_hll_large_cardinality() {
        let mut hll = HyperLogLog::new();
        for i in 0..10000 {
            hll.add(format!("element-{}", i).as_bytes());
        }
        let count = hll.count();
        // p=14 gives ~0.8% standard error, allow 5% margin
        assert!((9500..=10500).contains(&count), "count was {}", count);
    }
}
