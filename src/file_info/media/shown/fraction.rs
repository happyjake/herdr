//! Select an exact wire fraction within a measured rate interval.

use super::{Rate, NS_PER_SECOND};

#[derive(Clone, Copy)]
pub(super) struct Fraction(pub(super) u128, pub(super) u128);

impl Fraction {
    fn scaled(self, num: u128, den: u128) -> Self {
        Self(self.0 * num, self.1 * den)
    }

    fn rate(self) -> Option<Rate> {
        let (mut a, mut b) = (self.0, self.1);
        while b != 0 {
            (a, b) = (b, a % b);
        }
        Rate::even(
            u32::try_from(self.0.checked_div(a)?).ok()?,
            u32::try_from(self.1.checked_div(a)?).ok()?,
        )
    }
}

pub(super) fn measured_rate(frames: u64, ns: u64) -> Option<Rate> {
    if frames == 0 || ns == 0 {
        return None;
    }
    let elapsed = u128::from(frames) * u128::from(NS_PER_SECOND);
    let ns = u128::from(ns);
    // The two endpoints were rounded independently to nanoseconds.
    choose(
        Fraction(elapsed, ns + 1),
        Fraction(elapsed, (ns - 1).max(1)),
        Fraction(elapsed, ns),
    )
}

pub(super) fn choose(low: Fraction, high: Fraction, measured: Fraction) -> Option<Rate> {
    if let Some(integer) = nearest_whole(low, high, measured) {
        return Fraction(integer, 1).rate();
    }
    if let Some(rate) = nearest_whole(
        low.scaled(1001, 1000),
        high.scaled(1001, 1000),
        measured.scaled(1001, 1000),
    )
    .and_then(|integer| Fraction(integer * 1000, 1001).rate())
    {
        return Some(rate);
    }
    simplest(low, high)?.rate()
}

fn nearest_whole(low: Fraction, high: Fraction, measured: Fraction) -> Option<u128> {
    let least = low.0.div_ceil(low.1).max(1);
    let most = (high.0 / high.1).min(u128::from(u32::MAX));
    (least <= most).then(|| ((measured.0 + measured.1 / 2) / measured.1).clamp(least, most))
}

/// Remove the common whole part and invert until an integer fits. The
/// continued fraction built this way has the smallest denominator in the
/// closed interval, including when that fraction is one of its endpoints.
fn simplest(mut low: Fraction, mut high: Fraction) -> Option<Fraction> {
    let (mut p, mut q) = (1u128, 0u128);
    let (mut previous_p, mut previous_q) = (0u128, 1u128);
    loop {
        let integer = low.0.div_ceil(low.1);
        let high_whole = high.0 / high.1;
        let fits = integer <= high_whole;
        let part = if fits { integer } else { high_whole };
        let numerator = p.checked_mul(part)?.checked_add(previous_p)?;
        let denominator = q.checked_mul(part)?.checked_add(previous_q)?;
        if fits {
            return Some(Fraction(numerator, denominator));
        }
        (previous_p, p) = (p, numerator);
        (previous_q, q) = (q, denominator);
        (low, high) = (
            Fraction(high.1, high.0 % high.1),
            Fraction(low.1, low.0 % low.1),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_smallest_denominator_can_be_inside_or_at_an_endpoint() {
        assert_eq!(
            choose(Fraction(2, 7), Fraction(3, 8), Fraction(7, 20)),
            Rate::even(1, 3)
        );
        assert_eq!(
            choose(Fraction(3, 7), Fraction(9, 20), Fraction(4, 9)),
            Rate::even(3, 7)
        );
    }
}
