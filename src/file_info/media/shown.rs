//! Frame navigation derived from one presentation timeline.

use super::Rate;

pub(super) const MAX_STARTS: usize = 1_000_000;
const MAX_FRAME_TIMES: usize = 5000;
const NS_PER_SECOND: u64 = 1_000_000_000;
const NS_PER_MILLISECOND: u64 = 1_000_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Shown {
    frames: Option<u64>,
    rate: Option<Rate>,
    uneven: bool,
    times_us: Vec<u64>,
    first_ns: Option<u64>,
    last_ns: Option<u64>,
    end_ns: Option<u64>,
}

impl Shown {
    /// Starts are in presentation order on the file timeline. All times and
    /// the resolution of the source clock are in nanoseconds.
    pub(super) fn from_starts(
        starts_ns: impl IntoIterator<Item = u64>,
        end_ns: Option<u64>,
        tick_ns: u64,
    ) -> Option<Self> {
        let mut starts = starts_ns.into_iter();
        let first = starts.next()?;
        let mut shown = Self::counted(1);
        let mut frames = 1;
        shown.first_ns = Some(first);
        let mut clock = Clock::default();
        clock.observe(0, 0, tick_ns);
        // A remux can retain millisecond-rounded starts in a finer clock.
        // Keep that interpretation only if every start is on its grid.
        let mut milliseconds = (tick_ns != NS_PER_MILLISECOND
            && first.is_multiple_of(NS_PER_MILLISECOND))
        .then(|| {
            let mut clock = Clock::default();
            clock.observe(0, 0, NS_PER_MILLISECOND);
            clock
        });
        let mut previous = first;
        let mut shortest = u64::MAX;
        let mut longest = 0;
        shown.times_us.push(micros(first));
        for start in starts {
            let gap = start.checked_sub(previous).filter(|&gap| gap != 0)?;
            if frames == MAX_STARTS as u64 {
                return None;
            }
            shortest = shortest.min(gap);
            longest = longest.max(gap);
            if clock.even() {
                clock.observe(frames, start - first, tick_ns);
            }
            if !start.is_multiple_of(NS_PER_MILLISECOND) {
                milliseconds = None;
            } else if let Some(clock) = milliseconds.as_mut().filter(|clock| clock.even()) {
                clock.observe(frames, start - first, NS_PER_MILLISECOND);
            }
            frames += 1;
            if frames <= MAX_FRAME_TIMES as u64 {
                shown.times_us.push(micros(start));
            }
            previous = start;
        }
        shown.frames = Some(frames);
        shown.last_ns = Some(previous);
        shown.end_ns = end_ns.filter(|&end| end > previous);
        let clock = milliseconds.as_ref().unwrap_or(&clock);
        let even = clock.even();
        shown.uneven = !even;
        shown.rate = if even {
            clock_rate(
                clock,
                frames - 1,
                previous - first,
                shown.end_ns.map(|end| end - first),
            )
        } else {
            shown.end_ns.and_then(|end| {
                let mut rate = rate(frames, end - first)?;
                rate.uneven = Some((gap_rate(longest)?, gap_rate(shortest)?));
                Some(rate)
            })
        };
        if even || frames > MAX_FRAME_TIMES as u64 {
            shown.times_us.clear();
        }
        Some(shown)
    }

    pub(super) fn counted(frames: u64) -> Self {
        Self {
            frames: Some(frames),
            rate: None,
            uneven: false,
            times_us: Vec::new(),
            first_ns: None,
            last_ns: None,
            end_ns: None,
        }
    }

    /// Theora's identification header declares the playback clock itself.
    pub(super) fn theora(rate: Rate, frames: Option<u64>) -> Self {
        Self {
            rate: Some(rate),
            frames,
            ..Self::counted(0)
        }
    }

    pub(super) fn frames(&self) -> Option<u64> {
        self.frames
    }
    pub(super) fn rate(&self) -> Option<Rate> {
        self.rate
    }
    pub(super) fn uneven(&self) -> bool {
        self.uneven
    }
    pub(super) fn times_us(&self) -> &[u64] {
        &self.times_us
    }
    pub(super) fn first_frame_us(&self) -> Option<u64> {
        self.first_ns
            .map(micros)
            .filter(|&us| us != 0 && self.times_us.is_empty())
    }
    pub(super) fn last_ns(&self) -> Option<u64> {
        self.last_ns
    }
    pub(super) fn end_ns(&self) -> Option<u64> {
        self.end_ns
    }
}

fn micros(ns: u64) -> u64 {
    ns / 1000 + u64::from(ns % 1000 >= 500)
}

fn gap_rate(ns: u64) -> Option<u32> {
    u32::try_from((u128::from(NS_PER_SECOND) * 100 + u128::from(ns / 2)) / u128::from(ns)).ok()
}

fn clock_rate(clock: &Clock, gaps: u64, width: u64, duration: Option<u64>) -> Option<Rate> {
    if gaps == 0 {
        return rate(1, duration?);
    }
    let lower = clock.lower.limit?;
    let upper = clock.upper.limit?;
    let upper = Slope {
        rise: -upper.rise,
        run: upper.run,
    };
    let fits = |frames: u32, per: u32| {
        let period = Slope {
            rise: i128::from(per) * i128::from(NS_PER_SECOND),
            run: i128::from(frames),
        };
        lower.at_most(period) && period.at_most(upper)
    };
    let elapsed = u128::from(gaps) * u128::from(NS_PER_SECOND);
    // Conversion from an exact container clock to ns can introduce a
    // fractional ns of rounding. Preserve common fractional rates when the
    // observed elapsed time establishes them to that precision.
    for frames in [24_000, 30_000, 48_000, 60_000, 120_000] {
        let observed = u128::from(width) * u128::from(frames);
        let exact = u128::from(gaps) * 1001 * u128::from(NS_PER_SECOND);
        if observed.abs_diff(exact) <= u128::from(frames) && fits(frames, 1001) {
            return Rate::even(frames, 1001);
        }
    }
    // Prefer an integral clock when it satisfies every rounded timestamp,
    // even when rounding the endpoints perturbs their measured slope.
    if let Ok(frames) = u32::try_from((elapsed + u128::from(width / 2)) / u128::from(width)) {
        if frames > 0 && fits(frames, 1) {
            return Rate::even(frames, 1);
        }
    }
    let measured = Slope {
        rise: i128::from(width),
        run: i128::from(gaps),
    };
    let clock = if !lower.at_most(measured) {
        lower
    } else if !measured.at_most(upper) {
        upper
    } else {
        measured
    };
    rate(
        u64::try_from(clock.run).ok()?,
        u64::try_from(clock.rise).ok()?,
    )
    .filter(|rate| fits(rate.frames, rate.per))
}

fn rate(frames: u64, ns: u64) -> Option<Rate> {
    let numerator = u128::from(frames) * u128::from(NS_PER_SECOND);
    let denominator = u128::from(ns);
    if numerator == 0 || denominator == 0 {
        return None;
    }
    let (mut a, mut b) = (numerator, denominator);
    while b != 0 {
        (a, b) = (b, a % b);
    }
    if let (Ok(frames), Ok(per)) = (u32::try_from(numerator / a), u32::try_from(denominator / a)) {
        return Rate::even(frames, per);
    }
    // Preserve more precision than the rendered hundredths when the
    // wire's 32-bit numerator and denominator cannot hold the exact ratio.
    for per in [1_000_000, 10_000, 100] {
        let rounded = (numerator * u128::from(per) + denominator / 2) / denominator;
        if let Ok(frames) = u32::try_from(rounded) {
            let (mut a, mut b) = (frames, per);
            while b != 0 {
                (a, b) = (b, a % b);
            }
            return Rate::even(frames / a, per / a);
        }
    }
    None
}

#[derive(Default)]
pub(super) struct Clock {
    lower: Bounds,
    upper: Bounds,
}

impl Clock {
    pub(super) fn observe(&mut self, frame: u64, ns: u64, scale: u64) {
        let (frame, ns, scale) = (i128::from(frame), i128::from(ns), i128::from(scale));
        self.lower.include(Point { frame, ns }, scale);
        self.upper.include(Point { frame, ns: -ns }, scale);
    }

    pub(super) fn even(&self) -> bool {
        // The second bound is on the negated clock slope.
        self.lower
            .limit
            .zip(self.upper.limit)
            .is_none_or(|(lower, upper)| lower.rise * upper.run + upper.rise * lower.run <= 0)
    }
}

#[derive(Clone, Copy)]
struct Point {
    frame: i128,
    ns: i128,
}

#[derive(Clone, Copy)]
struct Slope {
    rise: i128,
    run: i128,
}

impl Slope {
    fn between(first: Point, last: Point) -> Self {
        Self {
            rise: last.ns - first.ns,
            run: last.frame - first.frame,
        }
    }

    fn at_most(self, other: Self) -> bool {
        self.rise * other.run <= other.rise * self.run
    }
}

#[derive(Default)]
struct Bounds {
    limit: Option<Slope>,
    hull: Vec<Point>,
}

impl Bounds {
    fn include(&mut self, point: Point, scale: i128) {
        // If each timestamp is rounded to the nearest tick, a pair's elapsed
        // time differs from its true elapsed time by at most one tick.
        let target = Point {
            ns: point.ns - scale,
            ..point
        };
        if let Some(slope) = self
            .steepest(target)
            .filter(|&slope| self.limit.is_none_or(|limit| limit.at_most(slope)))
        {
            self.limit = Some(slope);
        }
        // Only points on the lower convex hull can give a steeper lower bound
        // for a future timestamp. Frame indices arrive in increasing order.
        while let [.., before, last] = self.hull.as_slice() {
            if !Slope::between(*last, point).at_most(Slope::between(*before, *last)) {
                break;
            }
            self.hull.pop();
        }
        self.hull.push(point);
    }

    fn steepest(&self, point: Point) -> Option<Slope> {
        let (mut left, mut right) = (0, self.hull.len().checked_sub(1)?);
        while left < right {
            let middle = left + (right - left) / 2;
            let slope = Slope::between(*self.hull.get(middle)?, point);
            let next = Slope::between(*self.hull.get(middle + 1)?, point);
            if slope.at_most(next) {
                left = middle + 1;
            } else {
                right = middle;
            }
        }
        Some(Slope::between(*self.hull.get(left)?, point))
    }
}

#[cfg(test)]
mod clock_tests {
    use super::*;

    #[test]
    fn a_one_tick_difference_is_uneven_if_no_clock_fits_all_the_frames() {
        let mut clock = Clock::default();
        for (index, time) in [0, 33, 66, 99, 133, 167, 201].into_iter().enumerate() {
            clock.observe(index as u64, time, 1);
        }
        assert!(!clock.even());
    }

    #[test]
    fn clock_bounds_match_every_pair_of_frame_times() {
        // All twelve-bit patterns of short and long intervals.
        // Compare the hull against the direct pairwise constraints.
        for pattern in 0u32..4096 {
            let mut clock = Clock::default();
            let mut points = vec![Point { frame: 0, ns: 0 }];
            for index in 0..12 {
                let ns = points.last().unwrap().ns + 3 + i128::from((pattern >> index) & 1);
                points.push(Point {
                    frame: index + 1,
                    ns,
                });
            }
            let (mut min, mut max) = (Slope { rise: 0, run: 1 }, Slope { rise: 5, run: 1 });
            for (index, &point) in points.iter().enumerate() {
                clock.observe(point.frame as u64, point.ns as u64, 1);
                for &first in &points[..index] {
                    let slope = Slope::between(first, point);
                    let below = Slope {
                        rise: slope.rise - 1,
                        ..slope
                    };
                    let above = Slope {
                        rise: slope.rise + 1,
                        ..slope
                    };
                    if min.at_most(below) {
                        min = below;
                    }
                    if above.at_most(max) {
                        max = above;
                    }
                }
            }
            assert_eq!(clock.even(), min.at_most(max), "{pattern:012b}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_delayed_steady_clock_carries_its_origin() {
        let shown = Shown::from_starts(
            (4..14).map(|index| index * 100_000_000),
            Some(1_400_000_000),
            1_000_000,
        )
        .unwrap();
        assert_eq!(shown.frames(), Some(10));
        assert_eq!(shown.rate(), Rate::even(10, 1));
        assert_eq!(shown.first_frame_us(), Some(400_000));
        assert_eq!(shown.last_ns(), Some(1_300_000_000));
        assert_eq!(shown.end_ns(), Some(1_400_000_000));
        assert!(shown.times_us().is_empty());
    }

    #[test]
    fn a_rounded_ntsc_clock_retains_its_fraction() {
        let shown = Shown::from_starts(
            (0..31).map(|index| (index * 1_001_000_000 + 15) / 30),
            None,
            11_112,
        )
        .unwrap();
        assert_eq!(shown.rate(), Rate::even(30_000, 1001));
    }

    #[test]
    fn an_integral_rate_can_fit_a_clock_with_rounded_endpoints() {
        let shown = Shown::from_starts(
            (0..12).map(|index| (index * 1000 + 12) / 24 * 1_000_000),
            None,
            1_000_000,
        )
        .unwrap();
        assert_eq!(shown.rate(), Rate::even(24, 1));
    }

    #[test]
    fn a_millisecond_grid_survives_remuxing_to_a_finer_clock() {
        let starts = (0..30).map(|index| (index * 1000 + 15) / 30 * 1_000_000);
        let shown = Shown::from_starts(starts, Some(1_000_000_000), 62_500).unwrap();
        assert!(!shown.uneven());
        assert_eq!(shown.rate(), Rate::even(30, 1));

        let real_gap = [0, 100, 200, 500].map(|ms| ms * 1_000_000);
        assert!(Shown::from_starts(real_gap, None, 62_500).unwrap().uneven());

        let off_grid =
            (0..30).map(|index| (index * 1000 + 15) / 30 * 1_000_000 + u64::from(index == 29));
        assert!(Shown::from_starts(off_grid, None, 62_500).unwrap().uneven());
    }

    #[test]
    fn one_tick_of_difference_can_accumulate_into_a_change_of_cadence() {
        let start = (0..45).map(|i| if i < 30 { i } else { 30 + (i - 30) * 2 });
        let shown = Shown::from_starts(
            start.map(|i| i * 1_000_000_000 / 30),
            Some(2_000_000_000),
            33_333_334,
        )
        .unwrap();
        assert!(shown.uneven());
        assert_eq!(
            shown.rate(),
            Some(Rate {
                frames: 45,
                per: 2,
                uneven: Some((1500, 3000)),
            })
        );
    }

    #[test]
    fn uneven_average_includes_the_last_frame_and_not_initial_silence() {
        let starts = [400, 500, 700, 800].map(|ms| ms * 1_000_000);
        let shown = Shown::from_starts(starts, Some(1_000_000_000), 1_000_000).unwrap();
        assert_eq!(
            shown.rate(),
            Some(Rate {
                frames: 20,
                per: 3,
                uneven: Some((500, 1000))
            })
        );
        assert_eq!(shown.times_us(), &[400_000, 500_000, 700_000, 800_000]);
        assert_eq!(shown.first_frame_us(), None);
        let open = Shown::from_starts(starts, None, 1_000_000).unwrap();
        assert!(open.uneven());
        assert_eq!(open.rate(), None);
    }

    #[test]
    fn exactly_five_thousand_uneven_starts_are_kept() {
        for count in [5000, 5001] {
            let starts = (0..count)
                .map(|i| (i * 20 + 100 + if i >= 2500 { i - 2499 } else { 0 }) * 1_000_000);
            let shown = Shown::from_starts(starts, None, 1_000_000).unwrap();
            assert!(shown.uneven());
            assert_eq!(shown.frames(), Some(count));
            assert_eq!(shown.times_us().len(), if count == 5000 { 5000 } else { 0 });
            assert_eq!(
                shown.first_frame_us(),
                if count == 5000 { None } else { Some(100_000) }
            );
        }
    }

    #[test]
    fn a_known_count_can_stand_alone() {
        let shown = Shown::counted(42);
        assert_eq!(shown.frames(), Some(42));
        assert_eq!(shown.rate(), None);
        assert_eq!(shown.last_ns(), None);
    }
}
