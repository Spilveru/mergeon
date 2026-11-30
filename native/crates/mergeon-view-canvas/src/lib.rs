//! Aesthetic, read-only Live Canvas view (`mergeon-view-canvas`) for Mergeon.
//!
//! Renders an interactive 2D repository canvas (commits, Bézier branch lanes,
//! Live Working Tree Hub + animated file satellites, floating HUD, Commit
//! Inspector, and strictly read-only Diff Drawer) backed identically by local or
//! remote [`mergeon_observe::ObserveSource`] implementations.

pub mod anim;
pub mod camera;
mod canvas_view;
mod colors;
pub mod layout;

pub use anim::{
    BAR_SPRING_DURATION, BarSpring, CRYSTALLIZE_DURATION, CanvasAnimator, CommitCrystallize,
    FILE_PULSE_DURATION, FLOATING_DELTA_DURATION, FilePulse, FloatingDelta, WIRE_ACTIVE_DURATION,
};
pub use camera::{Camera, DEFAULT_ZOOM, MAX_ZOOM, MIN_ZOOM, ZoomTier};
pub use canvas_view::{CanvasView, CanvasViewEvent};
pub use layout::{
    BranchBadge, BranchBadgeKind, BranchEdge, CanvasOrientation, CanvasRect, CanvasScene,
    CommitCardNode, FileSatelliteNode, MAX_VISIBLE_SATELLITES, WorkingHubLayout,
};
