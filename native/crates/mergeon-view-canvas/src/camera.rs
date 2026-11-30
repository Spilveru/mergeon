//! Pure 2D pan/zoom camera with smooth target easing and LOD zoom tiers.

use crate::layout::CanvasRect;

pub const MIN_ZOOM: f32 = 0.35;
pub const MAX_ZOOM: f32 = 2.0;
pub const DEFAULT_ZOOM: f32 = 1.0;

const PAN_EPSILON: f32 = 0.25;
const ZOOM_EPSILON: f32 = 0.0005;
const SMOOTHING_SPEED: f32 = 14.0;

/// Level-of-detail tier controlling how much information commit cards show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ZoomTier {
    /// Zoom `< 0.65`: compact glowing commit dot + branch pills + truncated title pill.
    Overview,
    /// Zoom `0.65..1.25`: crisp card with badges, title, 2-line preview, author & date.
    Standard,
    /// Zoom `>= 1.25`: expanded card showing multi-line commit description directly on canvas.
    Detail,
}

impl ZoomTier {
    pub fn from_zoom(zoom: f32) -> Self {
        if zoom < 0.65 {
            Self::Overview
        } else if zoom < 1.25 {
            Self::Standard
        } else {
            Self::Detail
        }
    }
}

/// 2D affine viewport camera (`screen = world * zoom + pan`) with smooth easing.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Camera {
    pub pan_x: f32,
    pub pan_y: f32,
    pub zoom: f32,
    pub target_pan_x: f32,
    pub target_pan_y: f32,
    pub target_zoom: f32,
}

impl Default for Camera {
    fn default() -> Self {
        Self::new()
    }
}

impl Camera {
    pub fn new() -> Self {
        Self {
            pan_x: 0.0,
            pan_y: 0.0,
            zoom: DEFAULT_ZOOM,
            target_pan_x: 0.0,
            target_pan_y: 0.0,
            target_zoom: DEFAULT_ZOOM,
        }
    }

    pub fn zoom_tier(&self) -> ZoomTier {
        ZoomTier::from_zoom(self.zoom)
    }

    pub fn world_to_screen(&self, world: (f32, f32)) -> (f32, f32) {
        (
            world.0 * self.zoom + self.pan_x,
            world.1 * self.zoom + self.pan_y,
        )
    }

    pub fn screen_to_world(&self, screen: (f32, f32)) -> (f32, f32) {
        let z = self.zoom.max(MIN_ZOOM);
        ((screen.0 - self.pan_x) / z, (screen.1 - self.pan_y) / z)
    }

    pub fn visible_world_rect(&self, viewport_size: (f32, f32)) -> CanvasRect {
        let (min_x, min_y) = self.screen_to_world((0.0, 0.0));
        let (max_x, max_y) =
            self.screen_to_world((viewport_size.0.max(0.0), viewport_size.1.max(0.0)));
        CanvasRect::new(
            min_x,
            min_y,
            (max_x - min_x).max(0.0),
            (max_y - min_y).max(0.0),
        )
    }

    /// Zooms smoothly toward `screen_point` by multiplying target zoom by `factor`.
    pub fn zoom_at(&mut self, screen_point: (f32, f32), factor: f32) {
        let current_target_zoom = self.target_zoom.max(MIN_ZOOM);
        let new_zoom = (current_target_zoom * factor).clamp(MIN_ZOOM, MAX_ZOOM);
        let world_x = (screen_point.0 - self.target_pan_x) / current_target_zoom;
        let world_y = (screen_point.1 - self.target_pan_y) / current_target_zoom;
        self.target_zoom = new_zoom;
        self.target_pan_x = screen_point.0 - world_x * new_zoom;
        self.target_pan_y = screen_point.1 - world_y * new_zoom;
    }

    /// Pans directly by `(dx, dy)` screen pixels (1:1 responsive drag).
    pub fn pan_by(&mut self, dx: f32, dy: f32) {
        self.pan_x += dx;
        self.pan_y += dy;
        self.target_pan_x += dx;
        self.target_pan_y += dy;
    }

    /// Smoothly animates the camera so `world_point` lands at the viewport center.
    pub fn animate_to_center_world(
        &mut self,
        world_point: (f32, f32),
        viewport_size: (f32, f32),
        target_zoom: f32,
    ) {
        let clamped_zoom = target_zoom.clamp(MIN_ZOOM, MAX_ZOOM);
        self.target_zoom = clamped_zoom;
        self.target_pan_x = viewport_size.0 * 0.5 - world_point.0 * clamped_zoom;
        self.target_pan_y = viewport_size.1 * 0.5 - world_point.1 * clamped_zoom;
    }

    /// Immediately centers `world_point` without animation (used for initial framing or reduced motion).
    pub fn jump_to_center_world(
        &mut self,
        world_point: (f32, f32),
        viewport_size: (f32, f32),
        target_zoom: f32,
    ) {
        self.animate_to_center_world(world_point, viewport_size, target_zoom);
        self.snap_to_target();
    }

    /// Snaps current camera state immediately to target state.
    pub fn snap_to_target(&mut self) {
        self.pan_x = self.target_pan_x;
        self.pan_y = self.target_pan_y;
        self.zoom = self.target_zoom;
    }

    pub fn is_animating(&self) -> bool {
        (self.pan_x - self.target_pan_x).abs() > PAN_EPSILON
            || (self.pan_y - self.target_pan_y).abs() > PAN_EPSILON
            || (self.zoom - self.target_zoom).abs() > ZOOM_EPSILON
    }

    /// Advances easing by `dt_secs`. Returns `true` while still animating,
    /// `false` once settled (allowing 0% idle CPU).
    pub fn step(&mut self, dt_secs: f32) -> bool {
        if !self.is_animating() {
            self.snap_to_target();
            return false;
        }
        let dt = dt_secs.clamp(0.0, 0.1);
        let alpha = 1.0 - (-SMOOTHING_SPEED * dt).exp();
        self.pan_x += (self.target_pan_x - self.pan_x) * alpha;
        self.pan_y += (self.target_pan_y - self.pan_y) * alpha;
        self.zoom += (self.target_zoom - self.zoom) * alpha;

        if !self.is_animating() {
            self.snap_to_target();
            false
        } else {
            true
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn world_and_screen_transforms_round_trip() {
        let mut cam = Camera::new();
        cam.pan_by(120.0, -45.0);
        cam.zoom_at((300.0, 200.0), 1.5);
        cam.snap_to_target();

        let world = (42.5, -18.25);
        let screen = cam.world_to_screen(world);
        let round_tripped = cam.screen_to_world(screen);
        assert!((round_tripped.0 - world.0).abs() < 1e-3);
        assert!((round_tripped.1 - world.1).abs() < 1e-3);
    }

    #[test]
    fn zoom_at_preserves_world_point_under_cursor() {
        let mut cam = Camera::new();
        cam.jump_to_center_world((0.0, 0.0), (1000.0, 600.0), 1.0);
        let cursor = (720.0, 240.0);
        let world_before = cam.screen_to_world(cursor);

        cam.zoom_at(cursor, 1.4);
        cam.snap_to_target();
        let world_after = cam.screen_to_world(cursor);

        assert!((world_before.0 - world_after.0).abs() < 1e-3);
        assert!((world_before.1 - world_after.1).abs() < 1e-3);
    }

    #[test]
    fn zoom_clamps_to_min_and_max_and_maps_tiers() {
        let mut cam = Camera::new();
        cam.zoom_at((0.0, 0.0), 0.05);
        cam.snap_to_target();
        assert_eq!(cam.zoom, MIN_ZOOM);
        assert_eq!(cam.zoom_tier(), ZoomTier::Overview);

        cam.zoom_at((0.0, 0.0), 100.0);
        cam.snap_to_target();
        assert_eq!(cam.zoom, MAX_ZOOM);
        assert_eq!(cam.zoom_tier(), ZoomTier::Detail);

        cam.jump_to_center_world((0.0, 0.0), (800.0, 600.0), 1.0);
        assert_eq!(cam.zoom_tier(), ZoomTier::Standard);
    }

    #[test]
    fn camera_step_settles_to_idle() {
        let mut cam = Camera::new();
        cam.animate_to_center_world((300.0, -120.0), (1000.0, 700.0), 1.25);
        assert!(cam.is_animating());

        let mut steps = 0;
        while cam.step(1.0 / 60.0) {
            steps += 1;
            assert!(steps < 200, "camera should settle within ~2 seconds");
        }
        assert!(!cam.is_animating());
        assert_eq!(cam.zoom, 1.25);
        let centered = cam.world_to_screen((300.0, -120.0));
        assert!((centered.0 - 500.0).abs() < 0.5);
        assert!((centered.1 - 350.0).abs() < 0.5);
    }

    #[test]
    fn visible_world_rect_matches_viewport_and_zoom() {
        let mut cam = Camera::new();
        cam.jump_to_center_world((100.0, 50.0), (800.0, 400.0), 2.0);
        let vis = cam.visible_world_rect((800.0, 400.0));
        assert!((vis.width - 400.0).abs() < 1e-3);
        assert!((vis.height - 200.0).abs() < 1e-3);
        assert!((vis.center().0 - 100.0).abs() < 1e-3);
        assert!((vis.center().1 - 50.0).abs() < 1e-3);
    }
}
