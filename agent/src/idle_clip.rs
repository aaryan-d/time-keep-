//! Idle-aware ACTIVE time accounting — shared helper (mirrored in `server/src/idle_clip.rs`).
//!
//! Idle intervals come from `aw-watcher-afk` events with `data.status == "idle"`:
//! `[timestamp_ms, timestamp_ms + duration_ms]`. Heartbeat merge keeps one open
//! row per idle spell and transitions are clamped (no overlap), but rows can
//! still arrive out of order / overlapping across devices or restarts — so the
//! helpers here sort + merge into a disjoint union first. All intervals are
//! half-open `[start, end)`; length = `end - start`.
//!
//! Clipping is done at QUERY time (retroactive): raw events are never modified,
//! so "tracked time" excludes any overlap with idle without data loss.

/// Sort + merge raw `(start, end)` pairs into a disjoint, sorted union.
/// Empty or inverted intervals (`end <= start`) are dropped. Touching and
/// overlapping intervals merge into one.
pub fn merge_intervals(mut intervals: Vec<(i64, i64)>) -> Vec<(i64, i64)> {
    intervals.retain(|(s, e)| e > s);
    intervals.sort_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)));
    let mut out: Vec<(i64, i64)> = Vec::with_capacity(intervals.len());
    for (s, e) in intervals {
        match out.last_mut() {
            Some(last) if s <= last.1 => last.1 = last.1.max(e),
            _ => out.push((s, e)),
        }
    }
    out
}

/// Build merged idle intervals from raw `(timestamp_ms, duration_ms)` pairs
/// (afk "idle" events). Result is sorted + disjoint — the precondition for
/// [`active_ms`] / [`clip_to_active`].
pub fn build_idle_intervals(events: &[(i64, i64)]) -> Vec<(i64, i64)> {
    let raw: Vec<(i64, i64)> = events
        .iter()
        .map(|(ts, dur)| (*ts, ts.saturating_add(*dur)))
        .collect();
    merge_intervals(raw)
}

/// Active (non-idle) ms within `[start, end]`: the interval length minus the
/// union of idle overlaps. `idle` must be sorted + disjoint (output of
/// [`build_idle_intervals`]).
pub fn active_ms(start: i64, end: i64, idle: &[(i64, i64)]) -> i64 {
    if end <= start {
        return 0;
    }
    let mut covered = 0i64;
    for &(s, e) in idle {
        covered += (end.min(e) - start.max(s)).max(0);
    }
    (end - start) - covered
}

/// The non-idle sub-intervals of `[start, end]` — the gaps between idle
/// intervals. `idle` must be sorted + disjoint (output of [`build_idle_intervals`]).
pub fn clip_to_active(start: i64, end: i64, idle: &[(i64, i64)]) -> Vec<(i64, i64)> {
    if end <= start {
        return Vec::new();
    }
    let mut out: Vec<(i64, i64)> = Vec::new();
    let mut cursor = start;
    for &(s, e) in idle {
        // Clip the idle interval to the requested range.
        let (s, e) = (s.max(start), e.min(end));
        if e <= s || e <= cursor {
            continue; // outside the range, or already covered
        }
        if s > cursor {
            out.push((cursor, s)); // active gap before this idle interval
        }
        cursor = e;
    }
    if cursor < end {
        out.push((cursor, end)); // trailing active gap
    }
    out
}

// ---------------------------------------------------------------------------
// Tests: partial / full / no overlap, multiple intervals, merging
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_overlap_keeps_full_range() {
        let idle = build_idle_intervals(&[(1000, 100)]); // [1000, 1100]
        assert_eq!(active_ms(0, 500, &idle), 500);
        assert_eq!(clip_to_active(0, 500, &idle), vec![(0, 500)]);
    }

    #[test]
    fn partial_overlap_at_head() {
        let idle = build_idle_intervals(&[(100, 200)]); // [100, 300]
        assert_eq!(active_ms(0, 400, &idle), 200); // 400 - 200 overlap
        assert_eq!(clip_to_active(0, 400, &idle), vec![(0, 100), (300, 400)]);
    }

    #[test]
    fn partial_overlap_at_tail() {
        let idle = build_idle_intervals(&[(300, 200)]); // [300, 500]
        assert_eq!(active_ms(0, 400, &idle), 300); // only [300,400] is idle
        assert_eq!(clip_to_active(0, 400, &idle), vec![(0, 300)]);
    }

    #[test]
    fn full_overlap_yields_nothing() {
        let idle = build_idle_intervals(&[(100, 200)]); // [100, 300] covers [150, 250]
        assert_eq!(active_ms(150, 250, &idle), 0);
        assert!(clip_to_active(150, 250, &idle).is_empty());
    }

    #[test]
    fn idle_extending_past_range_is_clipped() {
        let idle = build_idle_intervals(&[(50, 1000)]); // [50, 1050] swallows [100, 200]
        assert_eq!(active_ms(100, 200, &idle), 0);
        assert!(clip_to_active(100, 200, &idle).is_empty());
    }

    #[test]
    fn multiple_idle_intervals_split_range() {
        let idle = build_idle_intervals(&[(100, 50), (300, 50)]); // [100,150], [300,350]
        assert_eq!(active_ms(0, 500, &idle), 400); // 500 - 2*50
        assert_eq!(clip_to_active(0, 500, &idle), vec![(0, 100), (150, 300), (350, 500)]);
    }

    #[test]
    fn overlapping_and_out_of_order_idle_intervals_merge() {
        // (300,100) → [300,400]; (100,250) → [100,350]: overlap merges to [100,400].
        let idle = build_idle_intervals(&[(300, 100), (100, 250), (600, 50)]);
        assert_eq!(idle, vec![(100, 400), (600, 650)]);
        assert_eq!(active_ms(0, 700, &idle), 350); // 700 - 300 - 50
        assert_eq!(clip_to_active(0, 700, &idle), vec![(0, 100), (400, 600), (650, 700)]);
    }

    #[test]
    fn touching_idle_intervals_merge_into_one() {
        let idle = build_idle_intervals(&[(100, 100), (200, 100)]); // [100,200] + [200,300]
        assert_eq!(idle, vec![(100, 300)]);
        assert_eq!(active_ms(0, 400, &idle), 200); // 400 - 200 idle
        assert_eq!(clip_to_active(0, 400, &idle), vec![(0, 100), (300, 400)]);
    }

    #[test]
    fn zero_and_negative_durations_are_dropped() {
        let idle = build_idle_intervals(&[(100, 0), (200, -5)]);
        assert!(idle.is_empty());
        assert_eq!(active_ms(0, 300, &idle), 300);
        assert_eq!(clip_to_active(0, 300, &idle), vec![(0, 300)]);
    }

    #[test]
    fn empty_range_is_safe() {
        let idle = build_idle_intervals(&[(100, 50)]);
        assert_eq!(active_ms(200, 200, &idle), 0);
        assert!(clip_to_active(200, 200, &idle).is_empty());
    }

    #[test]
    fn no_idle_means_full_active() {
        let idle: Vec<(i64, i64)> = Vec::new();
        assert_eq!(active_ms(10, 20, &idle), 10);
        assert_eq!(clip_to_active(10, 20, &idle), vec![(10, 20)]);
    }
}