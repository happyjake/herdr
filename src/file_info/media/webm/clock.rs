//! Determine whether one frame clock could have produced the stored times.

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
mod tests {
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
