//! Pure, GPUI-free animation state machine for the Live Canvas.
//!
//! Tracks file pulse halos, floating `+Δ / -Δ` badges, smooth diff-bar springs,
//! commit crystallization ripples, and active wire flow. Reports
//! `has_active(now) == false` as soon as all transitions finish so the view
//! consumes 0% CPU when idle.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use mergeon_observe::{FileDeltaKind, WorkingFileDelta};

pub const FILE_PULSE_DURATION: Duration = Duration::from_millis(4500);
pub const FLOATING_DELTA_DURATION: Duration = Duration::from_millis(2200);
pub const BAR_SPRING_DURATION: Duration = Duration::from_millis(450);
pub const CRYSTALLIZE_DURATION: Duration = Duration::from_millis(950);
pub const WIRE_ACTIVE_DURATION: Duration = Duration::from_millis(5000);

fn ease_out_cubic(t: f32) -> f32 {
    let inv = (1.0 - t.clamp(0.0, 1.0)).clamp(0.0, 1.0);
    1.0 - inv * inv * inv
}

/// Glowing aura pulse on a recently changed file satellite.
#[derive(Debug, Clone, PartialEq)]
pub struct FilePulse {
    pub path: String,
    pub kind: FileDeltaKind,
    pub started_at: Instant,
    pub duration: Duration,
}

impl FilePulse {
    /// Smoothly decays from `1.0` at `started_at` to `0.0` at `started_at + duration`.
    pub fn intensity(&self, now: Instant) -> f32 {
        let elapsed = now.saturating_duration_since(self.started_at);
        if elapsed >= self.duration || self.duration.is_zero() {
            return 0.0;
        }
        let progress = elapsed.as_secs_f32() / self.duration.as_secs_f32();
        (1.0 - ease_out_cubic(progress)).clamp(0.0, 1.0)
    }

    pub fn is_active(&self, now: Instant) -> bool {
        self.intensity(now) > 0.0
    }
}

/// Floating `+Δ / -Δ` indicator that drifts upward and fades out above a file satellite.
#[derive(Debug, Clone, PartialEq)]
pub struct FloatingDelta {
    pub id: u64,
    pub path: String,
    pub delta_add: i64,
    pub delta_del: i64,
    pub started_at: Instant,
    pub duration: Duration,
}

impl FloatingDelta {
    pub fn progress(&self, now: Instant) -> f32 {
        let elapsed = now.saturating_duration_since(self.started_at);
        if self.duration.is_zero() {
            return 1.0;
        }
        (elapsed.as_secs_f32() / self.duration.as_secs_f32()).clamp(0.0, 1.0)
    }

    pub fn is_active(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.started_at) < self.duration
    }

    /// Vertical drift offset in pixels (negative = upward).
    pub fn y_offset(&self, now: Instant) -> f32 {
        -28.0 * ease_out_cubic(self.progress(now))
    }

    /// Fade-in quickly, hold briefly, then fade smoothly to 0.
    pub fn opacity(&self, now: Instant) -> f32 {
        let p = self.progress(now);
        if p < 0.12 {
            (p / 0.12).clamp(0.0, 1.0)
        } else if p < 0.55 {
            1.0
        } else {
            (1.0 - (p - 0.55) / 0.45).clamp(0.0, 1.0)
        }
    }
}

/// Smoothly interpolates a file satellite's proportional `+add / -del` bar values.
#[derive(Debug, Clone, PartialEq)]
pub struct BarSpring {
    pub path: String,
    pub from_add: f32,
    pub to_add: f32,
    pub from_del: f32,
    pub to_del: f32,
    pub started_at: Instant,
    pub duration: Duration,
}

impl BarSpring {
    pub fn current(&self, now: Instant) -> (f32, f32) {
        let elapsed = now.saturating_duration_since(self.started_at);
        if elapsed >= self.duration || self.duration.is_zero() {
            return (self.to_add, self.to_del);
        }
        let t = ease_out_cubic(elapsed.as_secs_f32() / self.duration.as_secs_f32());
        (
            self.from_add + (self.to_add - self.from_add) * t,
            self.from_del + (self.to_del - self.from_del) * t,
        )
    }

    pub fn is_active(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.started_at) < self.duration
    }
}

/// Expanding ripple ring when `HEAD` advances to a new commit.
#[derive(Debug, Clone, PartialEq)]
pub struct CommitCrystallize {
    pub commit_hash: String,
    pub started_at: Instant,
    pub duration: Duration,
}

impl CommitCrystallize {
    pub fn progress(&self, now: Instant) -> f32 {
        let elapsed = now.saturating_duration_since(self.started_at);
        if self.duration.is_zero() {
            return 1.0;
        }
        (elapsed.as_secs_f32() / self.duration.as_secs_f32()).clamp(0.0, 1.0)
    }

    pub fn is_active(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.started_at) < self.duration
    }

    /// Returns `(radius_progress, opacity)` while active.
    pub fn ripple(&self, now: Instant) -> Option<(f32, f32)> {
        if !self.is_active(now) {
            return None;
        }
        let p = self.progress(now);
        let radius_t = ease_out_cubic(p);
        let opacity = (1.0 - p).powf(1.3).clamp(0.0, 1.0);
        Some((radius_t, opacity))
    }
}

/// Central animator managing all live canvas micro-animations with zero idle wakeups.
#[derive(Debug, Default)]
pub struct CanvasAnimator {
    pub reduced_motion: bool,
    pulses: HashMap<String, FilePulse>,
    floating_deltas: Vec<FloatingDelta>,
    bar_springs: HashMap<String, BarSpring>,
    crystallizes: Vec<CommitCrystallize>,
    last_activity: Option<Instant>,
    next_delta_id: u64,
}

impl CanvasAnimator {
    pub fn new(reduced_motion: bool) -> Self {
        Self {
            reduced_motion,
            ..Default::default()
        }
    }

    pub fn set_reduced_motion(&mut self, reduced_motion: bool) {
        self.reduced_motion = reduced_motion;
        if reduced_motion {
            self.clear();
        }
    }

    pub fn clear(&mut self) {
        self.pulses.clear();
        self.floating_deltas.clear();
        self.bar_springs.clear();
        self.crystallizes.clear();
        self.last_activity = None;
    }

    pub fn on_working_tree_deltas(&mut self, deltas: &[WorkingFileDelta], now: Instant) {
        if deltas.is_empty() || self.reduced_motion {
            return;
        }

        self.last_activity = Some(now);

        for delta in deltas {
            if delta.kind == FileDeltaKind::RemovedFromDirty {
                self.pulses.remove(&delta.path);
                self.bar_springs.remove(&delta.path);
                continue;
            }

            self.pulses.insert(
                delta.path.clone(),
                FilePulse {
                    path: delta.path.clone(),
                    kind: delta.kind,
                    started_at: now,
                    duration: FILE_PULSE_DURATION,
                },
            );

            if delta.delta_additions != 0 || delta.delta_deletions != 0 {
                self.next_delta_id = self.next_delta_id.wrapping_add(1);
                self.floating_deltas.push(FloatingDelta {
                    id: self.next_delta_id,
                    path: delta.path.clone(),
                    delta_add: delta.delta_additions,
                    delta_del: delta.delta_deletions,
                    started_at: now,
                    duration: FLOATING_DELTA_DURATION,
                });
            }

            let (from_add, from_del) = self
                .bar_springs
                .get(&delta.path)
                .map(|spring| spring.current(now))
                .unwrap_or_else(|| {
                    let prev_add = (delta.additions as i64 - delta.delta_additions).max(0) as f32;
                    let prev_del = (delta.deletions as i64 - delta.delta_deletions).max(0) as f32;
                    (prev_add, prev_del)
                });

            self.bar_springs.insert(
                delta.path.clone(),
                BarSpring {
                    path: delta.path.clone(),
                    from_add,
                    to_add: delta.additions as f32,
                    from_del,
                    to_del: delta.deletions as f32,
                    started_at: now,
                    duration: BAR_SPRING_DURATION,
                },
            );
        }
    }

    pub fn on_head_changed(&mut self, new_head_hash: &str, now: Instant) {
        if self.reduced_motion || new_head_hash.is_empty() {
            return;
        }
        self.last_activity = Some(now);
        self.crystallizes.push(CommitCrystallize {
            commit_hash: new_head_hash.to_string(),
            started_at: now,
            duration: CRYSTALLIZE_DURATION,
        });
    }

    pub fn prune(&mut self, now: Instant) {
        self.pulses.retain(|_, pulse| pulse.is_active(now));
        self.floating_deltas.retain(|delta| delta.is_active(now));
        self.bar_springs.retain(|_, spring| spring.is_active(now));
        self.crystallizes.retain(|c| c.is_active(now));
        if let Some(last) = self.last_activity
            && now.saturating_duration_since(last) >= WIRE_ACTIVE_DURATION
        {
            self.last_activity = None;
        }
    }

    /// Returns `true` if any pulse, floating delta, bar spring, commit ripple,
    /// or 5-second wire flow window is still active.
    pub fn has_active(&self, now: Instant) -> bool {
        if self.reduced_motion {
            return false;
        }
        if self.wire_flow_phase(now).is_some() {
            return true;
        }
        self.pulses.values().any(|p| p.is_active(now))
            || self.floating_deltas.iter().any(|d| d.is_active(now))
            || self.bar_springs.values().any(|s| s.is_active(now))
            || self.crystallizes.iter().any(|c| c.is_active(now))
    }

    pub fn file_glow(&self, path: &str, now: Instant) -> Option<(FileDeltaKind, f32)> {
        if self.reduced_motion {
            return None;
        }
        let pulse = self.pulses.get(path)?;
        let intensity = pulse.intensity(now);
        (intensity > 0.0).then_some((pulse.kind, intensity))
    }

    pub fn floating_deltas_for(&self, path: &str, now: Instant) -> Vec<&FloatingDelta> {
        if self.reduced_motion {
            return Vec::new();
        }
        self.floating_deltas
            .iter()
            .filter(|delta| delta.path == path && delta.is_active(now))
            .collect()
    }

    pub fn animated_stats(
        &self,
        path: &str,
        actual_add: u64,
        actual_del: u64,
        now: Instant,
    ) -> (f32, f32) {
        if self.reduced_motion {
            return (actual_add as f32, actual_del as f32);
        }
        match self.bar_springs.get(path) {
            Some(spring) if spring.is_active(now) => spring.current(now),
            _ => (actual_add as f32, actual_del as f32),
        }
    }

    pub fn crystallize_progress(&self, hash: &str, now: Instant) -> Option<f32> {
        if self.reduced_motion || hash.is_empty() {
            return None;
        }
        self.crystallizes
            .iter()
            .rev()
            .find(|c| {
                c.is_active(now)
                    && (c.commit_hash == hash
                        || c.commit_hash.starts_with(hash)
                        || hash.starts_with(&c.commit_hash))
            })
            .map(|c| c.progress(now))
    }

    /// Returns a repeating `[0.0, 1.0)` phase for wire flow pulses during the
    /// 5-second active window after the last delta or commit change.
    pub fn wire_flow_phase(&self, now: Instant) -> Option<f32> {
        if self.reduced_motion {
            return None;
        }
        let last = self.last_activity?;
        let elapsed = now.saturating_duration_since(last);
        if elapsed >= WIRE_ACTIVE_DURATION {
            return None;
        }
        Some((elapsed.as_secs_f32() * 0.85).fract())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn delta(
        path: &str,
        kind: FileDeltaKind,
        add: u64,
        del: u64,
        d_add: i64,
        d_del: i64,
    ) -> WorkingFileDelta {
        WorkingFileDelta {
            path: path.into(),
            kind,
            status: "M".into(),
            additions: add,
            deletions: del,
            delta_additions: d_add,
            delta_deletions: d_del,
        }
    }

    #[test]
    fn deltas_trigger_pulse_floating_badge_bar_spring_and_idle_after_expiry() {
        let start = Instant::now();
        let mut anim = CanvasAnimator::new(false);
        assert!(!anim.has_active(start));

        anim.on_working_tree_deltas(
            &[delta("src/lib.rs", FileDeltaKind::Modified, 25, 6, 10, 2)],
            start,
        );
        assert!(anim.has_active(start));

        // Mid-animation checks
        let t_mid = start + Duration::from_millis(200);
        let (kind, glow) = anim.file_glow("src/lib.rs", t_mid).unwrap();
        assert_eq!(kind, FileDeltaKind::Modified);
        assert!(glow > 0.5 && glow < 1.0);

        let floaters = anim.floating_deltas_for("src/lib.rs", t_mid);
        assert_eq!(floaters.len(), 1);
        assert_eq!(floaters[0].delta_add, 10);
        assert!(floaters[0].y_offset(t_mid) < 0.0);

        let (spring_add, spring_del) = anim.animated_stats("src/lib.rs", 25, 6, t_mid);
        assert!(spring_add > 15.0 && spring_add < 25.0);
        assert!(spring_del > 4.0 && spring_del < 6.0);
        assert!(anim.wire_flow_phase(t_mid).is_some());

        // After 5.1s everything has expired -> 0% idle CPU!
        let t_done = start + Duration::from_millis(5100);
        anim.prune(t_done);
        assert!(!anim.has_active(t_done));
        assert!(anim.file_glow("src/lib.rs", t_done).is_none());
        assert!(anim.floating_deltas_for("src/lib.rs", t_done).is_empty());
        assert!(anim.wire_flow_phase(t_done).is_none());
        assert_eq!(
            anim.animated_stats("src/lib.rs", 25, 6, t_done),
            (25.0, 6.0)
        );
    }

    #[test]
    fn head_changed_triggers_commit_crystallize_ripple() {
        let start = Instant::now();
        let mut anim = CanvasAnimator::new(false);
        anim.on_head_changed("abcdef123456", start);

        let t_mid = start + Duration::from_millis(300);
        let p = anim.crystallize_progress("abcdef123456", t_mid).unwrap();
        assert!(p > 0.2 && p < 0.5);

        let t_after = start + Duration::from_millis(1000);
        assert!(anim.crystallize_progress("abcdef123456", t_after).is_none());
    }

    #[test]
    fn reduced_motion_suppresses_all_active_animations() {
        let start = Instant::now();
        let mut anim = CanvasAnimator::new(true);
        anim.on_working_tree_deltas(
            &[delta("src/a.rs", FileDeltaKind::Added, 12, 0, 12, 0)],
            start,
        );
        anim.on_head_changed("deadbeef", start);
        assert!(!anim.has_active(start));
        assert!(anim.file_glow("src/a.rs", start).is_none());
        assert!(anim.crystallize_progress("deadbeef", start).is_none());
    }

    #[test]
    fn removed_from_dirty_clears_file_pulse_and_bar_spring() {
        let start = Instant::now();
        let mut anim = CanvasAnimator::new(false);
        anim.on_working_tree_deltas(
            &[delta("src/tmp.rs", FileDeltaKind::Added, 20, 0, 20, 0)],
            start,
        );
        assert!(anim.file_glow("src/tmp.rs", start).is_some());

        let t1 = start + Duration::from_millis(100);
        anim.on_working_tree_deltas(
            &[delta(
                "src/tmp.rs",
                FileDeltaKind::RemovedFromDirty,
                0,
                0,
                -20,
                0,
            )],
            t1,
        );
        assert!(anim.file_glow("src/tmp.rs", t1).is_none());
        assert_eq!(anim.animated_stats("src/tmp.rs", 0, 0, t1), (0.0, 0.0));
    }

    #[test]
    fn bar_spring_retargets_smoothly_from_inflight_position() {
        let start = Instant::now();
        let mut anim = CanvasAnimator::new(false);
        anim.on_working_tree_deltas(
            &[delta(
                "src/main.rs",
                FileDeltaKind::Modified,
                100,
                0,
                100,
                0,
            )],
            start,
        );
        let t_mid = start + Duration::from_millis(150);
        let (mid_add, _) = anim.animated_stats("src/main.rs", 100, 0, t_mid);
        assert!(mid_add > 10.0 && mid_add < 100.0);

        anim.on_working_tree_deltas(
            &[delta(
                "src/main.rs",
                FileDeltaKind::Modified,
                200,
                10,
                100,
                10,
            )],
            t_mid,
        );
        let (start_new, _) = anim.animated_stats("src/main.rs", 200, 10, t_mid);
        assert!((start_new - mid_add).abs() < 1e-3);
    }
}
