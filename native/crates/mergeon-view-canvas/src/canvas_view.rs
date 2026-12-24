//! Aesthetic, read-only Live Canvas GPUI view (`CanvasView`).
//!
//! Works identically for local and remote repositories through
//! `Arc<dyn ObserveSource>`. Renders a dot-grid vector canvas with smooth
//! Bézier branch edges, viewport-culled commit cards with 3 zoom-level detail
//! tiers, a Live Working Tree Hub with animated file satellites, a minimalist
//! floating HUD, a bottom-left Commit / Working Files Inspector, and a
//! strictly read-only slide-over Diff Drawer.

use std::cell::Cell;
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, BorderStyle, Bounds, BoxShadow, ContentMask, Context,
    DispatchPhase, Entity, EventEmitter, FocusHandle, Focusable, FontWeight, Hsla,
    InteractiveElement as _, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, ParentElement as _, PathBuilder, Pixels, Point, Render,
    ScrollWheelEvent, SharedString, StatefulInteractiveElement as _, Styled, Task, Window, canvas,
    div, point, px, quad, relative, rems, size, transparent_black,
};
use mergeon_git_query::{DiffOptions, DiffPayload, FileChange};
use mergeon_model::format::format_size;
use mergeon_observe::{
    DEFAULT_OBSERVE_COMMIT_LIMIT, FileDeltaKind, NetBranchDiff, NetBranchFileChange,
    ObserveConnectionState, ObserveDiffTarget, ObserveEvent, ObserveSnapshot, ObserveSource,
    ObserveSourceKind, ObservedWorktree, WorkingFileEntry, WorkingTreeSnapshot,
    compute_working_tree_deltas,
};
use mergeon_ui::style::{MergeonStyled as _, Radius, floating_shadow, text};
use mergeon_ui::theme::with_alpha;
use mergeon_ui::{ActivePaletteExt as _, IconTone, Lucide, SpinnerColor, SpinnerSize};
use mergeon_view_diff::{
    DiffViewMode, DiffViewer, code_font_family, ignore_whitespace_tooltip, view_toggle_label,
    whole_file_tooltip,
};

use crate::anim::CanvasAnimator;
use crate::camera::{Camera, DEFAULT_ZOOM, ZoomTier};
use crate::colors::resolve_color;
use crate::layout::{
    BranchBadge, BranchBadgeKind, CanvasDepth, CanvasFilter, CanvasManualOffsets,
    CanvasOrientation, CanvasRect, CanvasScene, CanvasScope, CommitCardNode, EdgeSegment,
    FileSatelliteNode, WorktreeBadgeNode, compact_dir_prefix, eval_cubic_bezier, split_path,
    worktree_display_labels,
};

const BRANCH_NET_VISIBLE_PAGE_SIZE: usize = 300;

/// Events emitted by [`CanvasView`] to its host shell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CanvasViewEvent {
    ToggleZenMode,
    OpenInTab(ObserveDiffTarget),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct BranchHighlight {
    label: String,
    tip_hash: String,
    lineage: HashSet<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum InspectorPanel {
    Commit(String),
    WorkingFiles,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum ChangesInspectorTab {
    #[default]
    WorkingTree,
    BranchNet,
}

#[derive(Debug, Clone)]
enum CommitFilesState {
    Idle,
    Loading,
    Ready(Vec<FileChange>),
    Error(String),
}

#[derive(Debug, Clone)]
enum WorktreeTreeState {
    Idle,
    Loading,
    Ready(WorkingTreeSnapshot),
    Error(String),
}

#[derive(Debug, Clone)]
enum BranchDiffState {
    Idle,
    Loading,
    Ready(NetBranchDiff),
    Error(String),
}

/// How the read-only Diff overlay is presented over the Canvas.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum DiffPresentation {
    /// Centered floating modal ("Diff Spotlight") — spacious for Split diffs and sibling file navigation.
    #[default]
    Spotlight,
    /// Smart floating dock: bottom sheet when Canvas is Horizontal, floating right card (below HUD) when Vertical.
    Docked,
}

impl DiffPresentation {
    fn toggle(self) -> Self {
        match self {
            Self::Spotlight => Self::Docked,
            Self::Docked => Self::Spotlight,
        }
    }
}

/// How long the "Live updated" badge stays visible after an in-place live refresh.
const LIVE_DIFF_BADGE_DURATION: Duration = Duration::from_millis(3500);
/// Cursor movement threshold in screen pixels before a press turns into a drag.
const DRAG_THRESHOLD_PX: f32 = 4.0;

#[derive(Debug, Clone, PartialEq, Eq)]
enum CanvasDragTarget {
    Pan,
    Commit(String),
    WorkingHub,
    Satellite(String),
    FileList,
    Worktree(String),
}

/// Zoom thresholds where Canvas cards transition to compact or folded forms so
/// screen-space boxes never overlap even down to `MIN_ZOOM` (35%).
const HUB_COMPACT_ZOOM_THRESHOLD: f32 = 0.78;
const SATELLITE_COMPACT_ZOOM_THRESHOLD: f32 = 0.78;
const SATELLITE_FOLD_ZOOM_THRESHOLD: f32 = 0.50;
const FILE_LIST_FOLD_ZOOM_THRESHOLD: f32 = 0.56;
const WORKTREE_COMPACT_ZOOM_THRESHOLD: f32 = 0.72;

fn commit_screen_rect(
    commit: &CommitCardNode,
    camera: &Camera,
    orientation: CanvasOrientation,
    show_commit_details: bool,
) -> CanvasRect {
    match camera.zoom_tier() {
        ZoomTier::Overview => {
            let (nx, ny) = camera.world_to_screen(commit.node_pos);
            let pill_max_w = match orientation {
                CanvasOrientation::Horizontal => {
                    (crate::layout::H_STEP_X * camera.zoom - 16.0).clamp(68.0, 148.0)
                }
                CanvasOrientation::Vertical => {
                    (crate::layout::V_LANE_STEP_X * camera.zoom - 26.0).clamp(68.0, 148.0)
                }
            };
            let pill_x = match orientation {
                CanvasOrientation::Horizontal => nx - pill_max_w * 0.5,
                CanvasOrientation::Vertical => nx + 14.0,
            };
            let pill_y = match orientation {
                CanvasOrientation::Horizontal => ny + 10.0,
                CanvasOrientation::Vertical => ny - 13.0,
            };
            CanvasRect::new(pill_x, pill_y, pill_max_w, 24.0)
        }
        ZoomTier::Standard | ZoomTier::Detail => {
            let (sx, _) = camera.world_to_screen((commit.card_rect.x, commit.card_rect.y));
            let (_, cy) = camera.world_to_screen(commit.card_rect.center());
            let w = (commit.card_rect.width * camera.zoom).max(150.0);
            let h = if show_commit_details {
                (commit.card_rect.height * camera.zoom).max(88.0)
            } else {
                (commit.card_rect.height * camera.zoom).max(38.0)
            };
            CanvasRect::new(sx, cy - h * 0.5, w, h)
        }
    }
}

fn hub_screen_rect(
    scene: &CanvasScene,
    camera: &Camera,
    orientation: CanvasOrientation,
) -> CanvasRect {
    let hub = scene.working_hub.hub_rect;
    let (sx, _) = camera.world_to_screen((hub.x, hub.y));
    let (_, cy) = camera.world_to_screen(hub.center());
    let (_, bottom_y) = camera.world_to_screen((hub.x, hub.bottom()));
    if camera.zoom < HUB_COMPACT_ZOOM_THRESHOLD {
        let w = if scene.working_hub.is_clean() {
            176.0
        } else {
            206.0
        };
        let h = 32.0;
        let top = match orientation {
            CanvasOrientation::Vertical => bottom_y - h,
            CanvasOrientation::Horizontal => cy - h * 0.5,
        };
        CanvasRect::new(sx, top, w, h)
    } else {
        let w = (hub.width * camera.zoom).max(186.0);
        let h = (hub.height * camera.zoom).max(84.0);
        let top = match orientation {
            CanvasOrientation::Vertical => bottom_y - h,
            CanvasOrientation::Horizontal => cy - h * 0.5,
        };
        CanvasRect::new(sx, top, w, h)
    }
}

fn satellite_screen_rect(
    sat: &FileSatelliteNode,
    hub_sr: CanvasRect,
    camera: &Camera,
    has_manual_offset: bool,
) -> CanvasRect {
    let (sx, _) = camera.world_to_screen((sat.rect.x, sat.rect.y));
    let (_, cy) = camera.world_to_screen(sat.rect.center());
    let (w, h) = if camera.zoom < SATELLITE_COMPACT_ZOOM_THRESHOLD {
        ((sat.rect.width * camera.zoom).clamp(156.0, 200.0), 26.0)
    } else {
        (
            (sat.rect.width * camera.zoom).max(176.0),
            (sat.rect.height * camera.zoom).max(46.0),
        )
    };
    let x = if has_manual_offset {
        sx
    } else {
        sx.max(hub_sr.right() + 24.0)
    };
    CanvasRect::new(x, cy - h * 0.5, w, h)
}

fn folded_satellites_summary_screen_rect(hub_sr: CanvasRect) -> CanvasRect {
    let h = 30.0;
    CanvasRect::new(hub_sr.right() + 24.0, hub_sr.center().1 - h * 0.5, 176.0, h)
}

fn file_list_screen_rect(
    world_rect: CanvasRect,
    hub_sr: CanvasRect,
    head_commit_sr: Option<CanvasRect>,
    camera: &Camera,
    orientation: CanvasOrientation,
    has_manual_offset: bool,
) -> CanvasRect {
    let (sx, _) = camera.world_to_screen((world_rect.x, world_rect.y));
    let (_, cy) = camera.world_to_screen(world_rect.center());
    if camera.zoom < FILE_LIST_FOLD_ZOOM_THRESHOLD {
        let w = 196.0;
        let h = 32.0;
        if has_manual_offset {
            CanvasRect::new(sx, cy - h * 0.5, w, h)
        } else {
            CanvasRect::new(hub_sr.right() + 24.0, hub_sr.center().1 - h * 0.5, w, h)
        }
    } else {
        let w = (world_rect.width * camera.zoom).clamp(220.0, 380.0);
        let h = (world_rect.height * camera.zoom).clamp(160.0, 360.0);
        let x = if has_manual_offset {
            sx
        } else {
            sx.max(hub_sr.right() + 24.0)
        };
        let mut top = cy - h * 0.5;
        if !has_manual_offset
            && orientation == CanvasOrientation::Vertical
            && let Some(head_sr) = head_commit_sr
        {
            top = top.min(head_sr.y - h - 18.0);
        }
        CanvasRect::new(x, top, w, h)
    }
}

fn worktree_screen_rect(
    wt: &WorktreeBadgeNode,
    camera: &Camera,
    orientation: CanvasOrientation,
    has_manual_offset: bool,
) -> CanvasRect {
    let (sx, _) = camera.world_to_screen((wt.rect.x, wt.rect.y));
    let (right_x, _) = camera.world_to_screen((wt.rect.right(), wt.rect.y));
    let (_, cy) = camera.world_to_screen(wt.rect.center());
    let (w, h) = if camera.zoom < WORKTREE_COMPACT_ZOOM_THRESHOLD {
        (168.0, 24.0)
    } else {
        (
            (wt.rect.width * camera.zoom).max(162.0),
            (wt.rect.height * camera.zoom).max(50.0),
        )
    };
    let x = if has_manual_offset {
        sx
    } else {
        match orientation {
            CanvasOrientation::Vertical => right_x - w,
            CanvasOrientation::Horizontal => sx,
        }
    };
    CanvasRect::new(x, cy - h * 0.5, w, h)
}

fn screen_connector_endpoints(from: CanvasRect, to: CanvasRect) -> ((f32, f32), (f32, f32)) {
    if to.center().0 >= from.center().0 {
        ((from.right(), from.center().1), (to.x, to.center().1))
    } else {
        ((from.x, from.center().1), (to.right(), to.center().1))
    }
}

#[derive(Debug, Clone)]
struct DiffSiblingFile {
    path: String,
    status: String,
    additions: u64,
    deletions: u64,
}

#[derive(Debug, Clone)]
struct DiffDrawerState {
    target: ObserveDiffTarget,
    path: String,
    status: String,
    subtitle: String,
    additions: u64,
    deletions: u64,
    both_sides: bool,
    loading: bool,
    payload: Option<DiffPayload>,
    error: Option<String>,
    last_live_refresh: Option<Instant>,
}

/// Interactive, read-only Live Git Canvas view.
pub struct CanvasView {
    source: Arc<dyn ObserveSource>,
    source_kind: ObserveSourceKind,
    connection: ObserveConnectionState,
    allow_open_in_tab: bool,
    zen_mode: bool,

    snapshot: ObserveSnapshot,
    has_loaded_snapshot: bool,
    load_error: Option<String>,
    last_heartbeat_ms: Option<u64>,

    orientation: CanvasOrientation,
    filter: CanvasFilter,
    filter_popover_open: bool,
    worktree_popover_open: bool,
    manual_offsets: CanvasManualOffsets,
    scene: CanvasScene,
    camera: Camera,
    animator: CanvasAnimator,
    last_frame_at: Option<Instant>,

    viewport_bounds: Rc<Cell<Bounds<Pixels>>>,
    has_framed_initial: bool,
    initial_frame_retries: u8,

    drag_target: Option<CanvasDragTarget>,
    drag_start_pos: Point<Pixels>,
    drag_last_pos: Point<Pixels>,
    drag_moved: bool,
    suppress_next_click: bool,

    highlighted_branch: Option<BranchHighlight>,
    hovered_branch: Option<BranchHighlight>,
    inspector: Option<InspectorPanel>,
    inspector_tab: ChangesInspectorTab,
    selected_worktree: Option<String>,
    /// Sesiones de agentes de los terminales: un robot en el worktree donde
    /// corre cada una.
    agent_marks: Vec<mergeon_agent::AgentMark>,
    worktree_tree_for: Option<String>,
    worktree_tree_state: WorktreeTreeState,
    selected_base_ref: Option<String>,
    branch_diff_key: Option<(Option<String>, Option<String>)>,
    branch_diff_state: BranchDiffState,
    branch_net_visible_limit: usize,
    commit_files_for: Option<String>,
    commit_files_state: CommitFilesState,

    diff_drawer: Option<DiffDrawerState>,
    diff_presentation: DiffPresentation,
    diff_viewer: Entity<DiffViewer>,
    diff_view_mode: DiffViewMode,
    ignore_whitespace: bool,
    whole_file: bool,
    diff_generation: u64,

    focus_handle: FocusHandle,
    worktree_tree_pending_refresh: bool,
    branch_diff_pending_refresh: bool,
    _snapshot_task: Option<Task<()>>,
    _commit_files_task: Option<Task<()>>,
    _worktree_tree_task: Option<Task<()>>,
    _branch_diff_task: Option<Task<()>>,
    _diff_task: Option<Task<()>>,
}

impl EventEmitter<CanvasViewEvent> for CanvasView {}

impl Focusable for CanvasView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl CanvasView {
    pub fn new(
        source: Arc<dyn ObserveSource>,
        connection: ObserveConnectionState,
        allow_open_in_tab: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let source_kind = source.source_kind();
        let diff_viewer = cx.new(|cx| DiffViewer::new(window, cx));
        let focus_handle = cx.focus_handle();
        let orientation = CanvasOrientation::Horizontal;
        let filter = CanvasFilter::default();
        let snapshot = ObserveSnapshot::default();
        let scene = CanvasScene::build_filtered(
            &snapshot,
            orientation,
            &filter,
            &CanvasManualOffsets::default(),
        );

        let mut view = Self {
            source,
            source_kind,
            connection,
            allow_open_in_tab,
            zen_mode: false,
            snapshot,
            has_loaded_snapshot: false,
            load_error: None,
            last_heartbeat_ms: None,
            orientation,
            filter,
            filter_popover_open: false,
            worktree_popover_open: false,
            manual_offsets: CanvasManualOffsets::default(),
            scene,
            camera: Camera::new(),
            animator: CanvasAnimator::new(false),
            last_frame_at: None,
            viewport_bounds: Rc::new(Cell::new(Bounds::default())),
            has_framed_initial: false,
            initial_frame_retries: 0,
            drag_target: None,
            drag_start_pos: Point::default(),
            drag_last_pos: Point::default(),
            drag_moved: false,
            suppress_next_click: false,
            highlighted_branch: None,
            hovered_branch: None,
            inspector: None,
            inspector_tab: ChangesInspectorTab::WorkingTree,
            selected_worktree: None,
            agent_marks: Vec::new(),
            worktree_tree_for: None,
            worktree_tree_state: WorktreeTreeState::Idle,
            selected_base_ref: None,
            branch_diff_key: None,
            branch_diff_state: BranchDiffState::Idle,
            branch_net_visible_limit: BRANCH_NET_VISIBLE_PAGE_SIZE,
            commit_files_for: None,
            commit_files_state: CommitFilesState::Idle,
            diff_drawer: None,
            diff_presentation: DiffPresentation::Spotlight,
            diff_viewer,
            diff_view_mode: DiffViewMode::Unified,
            ignore_whitespace: false,
            whole_file: false,
            diff_generation: 0,
            focus_handle,
            worktree_tree_pending_refresh: false,
            branch_diff_pending_refresh: false,
            _snapshot_task: None,
            _commit_files_task: None,
            _worktree_tree_task: None,
            _branch_diff_task: None,
            _diff_task: None,
        };
        window.focus(&view.focus_handle, cx);
        view.refresh(cx);
        view
    }

    pub fn apply_snapshot(&mut self, snapshot: ObserveSnapshot, cx: &mut Context<Self>) {
        let now = Instant::now();
        let mut changed_paths = HashSet::new();

        if self.has_loaded_snapshot {
            let deltas =
                compute_working_tree_deltas(&self.snapshot.working_tree, &snapshot.working_tree);
            for d in &deltas {
                changed_paths.insert(d.path.clone());
            }
            self.animator.on_working_tree_deltas(&deltas, now);

            if snapshot.head_hash != self.snapshot.head_hash
                && let Some(new_head) = snapshot.head_hash.as_deref()
            {
                self.animator.on_head_changed(new_head, now);
            }
        }

        self.snapshot = snapshot;
        self.has_loaded_snapshot = true;
        self.load_error = None;
        self.rebuild_scene();

        if !self.has_framed_initial {
            self.try_initial_frame();
        }

        if !changed_paths.is_empty() {
            self.maybe_refresh_open_working_diff(&changed_paths, cx);
        }
        self.reconcile_selected_worktree();
        self.refresh_active_inspectors(cx);

        cx.notify();
    }

    pub fn apply_event(&mut self, event: ObserveEvent, cx: &mut Context<Self>) {
        match event {
            ObserveEvent::Snapshot { snapshot } => {
                // Remoto: los agentes vienen del spool del host.
                self.set_remote_agents(&snapshot.agents, cx);
                self.apply_snapshot(snapshot, cx)
            }
            ObserveEvent::AgentsUpdated { agents, .. } => self.set_remote_agents(&agents, cx),
            ObserveEvent::WorkingTreeUpdated {
                working_tree,
                deltas,
                timestamp_ms,
            } => {
                let now = Instant::now();
                let effective_deltas = if deltas.is_empty() {
                    compute_working_tree_deltas(&self.snapshot.working_tree, &working_tree)
                } else {
                    deltas
                };
                let changed_paths: HashSet<String> =
                    effective_deltas.iter().map(|d| d.path.clone()).collect();
                self.animator.on_working_tree_deltas(&effective_deltas, now);
                self.snapshot.working_tree = working_tree;
                for wt in &mut self.snapshot.worktrees {
                    if wt.is_current {
                        wt.dirty_files = self.snapshot.working_tree.files.len();
                        wt.additions = self.snapshot.working_tree.total_additions;
                        wt.deletions = self.snapshot.working_tree.total_deletions;
                    }
                }
                self.snapshot.timestamp_ms = timestamp_ms;
                self.rebuild_scene();
                if !changed_paths.is_empty() {
                    self.maybe_refresh_open_working_diff(&changed_paths, cx);
                    self.refresh_active_inspectors(cx);
                }
                cx.notify();
            }
            ObserveEvent::GraphUpdated {
                current_branch,
                head_hash,
                branches,
                commits,
                working_tree,
                worktrees,
                deltas,
                timestamp_ms,
            } => {
                let now = Instant::now();
                let effective_deltas = if deltas.is_empty() {
                    compute_working_tree_deltas(&self.snapshot.working_tree, &working_tree)
                } else {
                    deltas
                };
                let changed_paths: HashSet<String> =
                    effective_deltas.iter().map(|d| d.path.clone()).collect();
                if self.has_loaded_snapshot
                    && head_hash != self.snapshot.head_hash
                    && let Some(new_head) = head_hash.as_deref()
                {
                    self.animator.on_head_changed(new_head, now);
                }
                self.animator.on_working_tree_deltas(&effective_deltas, now);
                self.snapshot.current_branch = current_branch;
                self.snapshot.head_hash = head_hash;
                self.snapshot.branches = branches;
                self.snapshot.commits = commits;
                self.snapshot.working_tree = working_tree;
                self.snapshot.worktrees = worktrees;
                self.snapshot.timestamp_ms = timestamp_ms;
                self.has_loaded_snapshot = true;
                self.rebuild_scene();
                if !self.has_framed_initial {
                    self.try_initial_frame();
                }
                if !changed_paths.is_empty() {
                    self.maybe_refresh_open_working_diff(&changed_paths, cx);
                }
                self.reconcile_selected_worktree();
                self.refresh_active_inspectors(cx);
                cx.notify();
            }
            ObserveEvent::Heartbeat { timestamp_ms } => {
                self.last_heartbeat_ms = Some(timestamp_ms);
            }
        }
    }

    pub fn set_connection_state(&mut self, state: ObserveConnectionState, cx: &mut Context<Self>) {
        if self.connection != state {
            self.connection = state;
            cx.notify();
        }
    }

    pub fn set_zen_mode(&mut self, zen: bool, cx: &mut Context<Self>) {
        if self.zen_mode != zen {
            self.zen_mode = zen;
            cx.notify();
        }
    }

    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        let source = Arc::clone(&self.source);
        let read =
            cx.background_spawn(async move { source.snapshot(DEFAULT_OBSERVE_COMMIT_LIMIT) });
        self._snapshot_task = Some(cx.spawn(async move |this, cx| {
            let result = read.await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(snapshot) => this.apply_snapshot(snapshot, cx),
                    Err(error) => {
                        log::warn!("Live Canvas snapshot failed: {error}");
                        this.load_error = Some(error.to_string());
                        cx.notify();
                    }
                }
                this._snapshot_task = None;
            });
        }));
    }

    // -----------------------------------------------------------------------
    // Internal state transitions
    // -----------------------------------------------------------------------

    fn rebuild_scene(&mut self) {
        self.scene = CanvasScene::build_filtered(
            &self.snapshot,
            self.orientation,
            &self.filter,
            &self.manual_offsets,
        );
        if let Some(highlight) = &mut self.highlighted_branch {
            highlight.lineage = self.scene.lineage_hashes(&highlight.tip_hash);
        }
        if let Some(hovered) = &mut self.hovered_branch {
            hovered.lineage = self.scene.lineage_hashes(&hovered.tip_hash);
        }
    }

    fn apply_filter_change(&mut self, recenter: bool, cx: &mut Context<Self>) {
        self.manual_offsets.clear();
        self.rebuild_scene();
        if recenter {
            self.center_on_head(cx);
        } else {
            cx.notify();
        }
    }

    fn set_scope(&mut self, scope: CanvasScope, cx: &mut Context<Self>) {
        if self.filter.scope != scope {
            self.filter.scope = scope;
            self.apply_filter_change(true, cx);
        }
    }

    fn set_depth(&mut self, depth: CanvasDepth, cx: &mut Context<Self>) {
        if self.filter.depth != depth {
            self.filter.depth = depth;
            self.apply_filter_change(true, cx);
        }
    }

    fn toggle_hide_remote_only(&mut self, cx: &mut Context<Self>) {
        self.filter.hide_remote_only = !self.filter.hide_remote_only;
        self.apply_filter_change(false, cx);
    }

    fn toggle_show_worktrees(&mut self, cx: &mut Context<Self>) {
        self.filter.show_worktrees = !self.filter.show_worktrees;
        self.apply_filter_change(false, cx);
    }

    fn toggle_collapse_satellites(&mut self, cx: &mut Context<Self>) {
        self.filter.collapse_satellites = !self.filter.collapse_satellites;
        self.apply_filter_change(false, cx);
    }

    fn toggle_commit_details(&mut self, cx: &mut Context<Self>) {
        self.filter.show_commit_details = !self.filter.show_commit_details;
        self.apply_filter_change(false, cx);
    }

    fn reset_filter(&mut self, cx: &mut Context<Self>) {
        if !self.filter.is_default() {
            self.filter = CanvasFilter::default();
            self.apply_filter_change(true, cx);
        }
    }

    fn start_drag(
        &mut self,
        target: CanvasDragTarget,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus_handle, cx);
        self.drag_target = Some(target);
        self.drag_start_pos = position;
        self.drag_last_pos = position;
        self.drag_moved = false;
        self.suppress_next_click = false;
        cx.notify();
    }

    fn take_suppressed_click(&mut self) -> bool {
        let suppressed = self.suppress_next_click;
        self.suppress_next_click = false;
        suppressed
    }

    fn reset_manual_layout(&mut self, cx: &mut Context<Self>) {
        if !self.manual_offsets.is_empty() {
            self.manual_offsets.clear();
            self.rebuild_scene();
            cx.notify();
        }
    }

    fn active_branch_highlight(&self) -> Option<&BranchHighlight> {
        self.highlighted_branch
            .as_ref()
            .or(self.hovered_branch.as_ref())
    }

    fn set_hovered_branch(
        &mut self,
        hovered: bool,
        label: String,
        tip_hash: String,
        cx: &mut Context<Self>,
    ) {
        if hovered {
            let already = self
                .hovered_branch
                .as_ref()
                .is_some_and(|h| h.label == label && h.tip_hash == tip_hash);
            if !already {
                let lineage = self.scene.lineage_hashes(&tip_hash);
                self.hovered_branch = Some(BranchHighlight {
                    label,
                    tip_hash,
                    lineage,
                });
                cx.notify();
            }
        } else if self
            .hovered_branch
            .as_ref()
            .is_some_and(|h| h.label == label && h.tip_hash == tip_hash)
        {
            self.hovered_branch = None;
            cx.notify();
        }
    }

    fn viewport_size(&self) -> (f32, f32) {
        let b = self.viewport_bounds.get();
        (f32::from(b.size.width), f32::from(b.size.height))
    }

    fn hero_world_focus(&self) -> (f32, f32) {
        let head = self.scene.head_pos;
        let hub = &self.scene.working_hub;
        let hub_c = hub.hub_rect.center();
        let (vw, vh) = self.viewport_size();
        let mut cluster_right = hub.hub_rect.right();
        for sat in &hub.satellites {
            cluster_right = cluster_right.max(sat.rect.right());
        }
        if let Some(file_list) = hub.file_list_rect {
            cluster_right = cluster_right.max(file_list.right());
        }
        match self.orientation {
            CanvasOrientation::Horizontal => {
                let base_x = if hub.is_clean() {
                    (head.0 + hub_c.0) * 0.5 - 40.0
                } else {
                    (head.0 + hub_c.0) * 0.5 + 30.0
                };
                // Ensure orbiting satellites or the scrollable Changed Files card
                // sit comfortably inside the right edge of the viewport.
                let min_x_for_right = if vw > 320.0 {
                    cluster_right - vw * 0.5 + 36.0
                } else {
                    base_x
                };
                let focus_x = base_x.max(min_x_for_right);
                let focus_y = if hub.is_clean() {
                    head.1 + 48.0
                } else {
                    head.1 + 36.0
                };
                (focus_x, focus_y)
            }
            CanvasOrientation::Vertical => {
                // Keep the top-most satellite / Working Tree Hub comfortably
                // below the top HUD bar while keeping HEAD clearly visible.
                let mut cluster_top = hub.hub_rect.y;
                for sat in &hub.satellites {
                    cluster_top = cluster_top.min(sat.rect.y);
                }
                if let Some(file_list) = hub.file_list_rect {
                    cluster_top = cluster_top.min(file_list.y);
                }
                let base_x = if hub.is_clean() {
                    head.0 + 130.0
                } else {
                    head.0 + 210.0
                };
                let min_x_for_right = if vw > 320.0 {
                    cluster_right - vw * 0.5 + 36.0
                } else {
                    base_x
                };
                let focus_x = base_x.max(min_x_for_right);
                let desired_top_margin = 92.0;
                let max_focus_y_for_top = if vh > 160.0 {
                    cluster_top + vh * 0.5 - desired_top_margin
                } else {
                    cluster_top + 280.0
                };
                let ideal_y = (head.1 * 0.55 + hub_c.1 * 0.45) + 32.0;
                (focus_x, ideal_y.min(max_focus_y_for_top))
            }
        }
    }

    fn try_initial_frame(&mut self) {
        let (vw, vh) = self.viewport_size();
        if vw > 1.0 && vh > 1.0 {
            self.camera
                .jump_to_center_world(self.hero_world_focus(), (vw, vh), DEFAULT_ZOOM);
            self.has_framed_initial = true;
        }
    }

    fn center_on_head(&mut self, cx: &mut Context<Self>) {
        let (vw, vh) = self.viewport_size();
        let viewport = if vw > 1.0 && vh > 1.0 {
            (vw, vh)
        } else {
            (1200.0, 760.0)
        };
        let target = self.hero_world_focus();
        if self.animator.reduced_motion {
            self.camera
                .jump_to_center_world(target, viewport, DEFAULT_ZOOM);
        } else {
            self.camera
                .animate_to_center_world(target, viewport, DEFAULT_ZOOM);
        }
        cx.notify();
    }

    fn zoom_step(&mut self, factor: f32, cx: &mut Context<Self>) {
        let (vw, vh) = self.viewport_size();
        let center = if vw > 1.0 && vh > 1.0 {
            (vw * 0.5, vh * 0.5)
        } else {
            (600.0, 380.0)
        };
        self.camera.zoom_at(center, factor);
        if self.animator.reduced_motion {
            self.camera.snap_to_target();
        }
        cx.notify();
    }

    fn reset_zoom(&mut self, cx: &mut Context<Self>) {
        let (vw, vh) = self.viewport_size();
        let center = if vw > 1.0 && vh > 1.0 {
            (vw * 0.5, vh * 0.5)
        } else {
            (600.0, 380.0)
        };
        let factor = DEFAULT_ZOOM / self.camera.target_zoom.max(0.01);
        self.camera.zoom_at(center, factor);
        if self.animator.reduced_motion {
            self.camera.snap_to_target();
        }
        cx.notify();
    }

    fn toggle_orientation(&mut self, cx: &mut Context<Self>) {
        self.orientation = self.orientation.toggle();
        self.manual_offsets.clear();
        self.rebuild_scene();
        self.center_on_head(cx);
    }

    fn toggle_reduced_motion(&mut self, cx: &mut Context<Self>) {
        let next = !self.animator.reduced_motion;
        self.animator.set_reduced_motion(next);
        if next {
            self.camera.snap_to_target();
        }
        cx.notify();
    }

    fn toggle_branch_highlight(&mut self, label: String, tip_hash: String, cx: &mut Context<Self>) {
        let already = self
            .highlighted_branch
            .as_ref()
            .is_some_and(|h| h.label == label && h.tip_hash == tip_hash);
        if already {
            self.highlighted_branch = None;
        } else {
            let lineage = self.scene.lineage_hashes(&tip_hash);
            self.highlighted_branch = Some(BranchHighlight {
                label,
                tip_hash,
                lineage,
            });
        }
        cx.notify();
    }

    fn select_commit(&mut self, full_hash: String, cx: &mut Context<Self>) {
        self.inspector = Some(InspectorPanel::Commit(full_hash.clone()));
        if self.commit_files_for.as_deref() == Some(full_hash.as_str())
            && matches!(
                self.commit_files_state,
                CommitFilesState::Ready(_) | CommitFilesState::Loading
            )
        {
            cx.notify();
            return;
        }

        self.commit_files_for = Some(full_hash.clone());
        self.commit_files_state = CommitFilesState::Loading;

        let source = Arc::clone(&self.source);
        let requested_hash = full_hash.clone();
        let read = cx.background_spawn(async move { source.commit_files(&requested_hash) });
        self._commit_files_task = Some(cx.spawn(async move |this, cx| {
            let result = read.await;
            let _ = this.update(cx, |this, cx| {
                if this.commit_files_for.as_deref() != Some(full_hash.as_str()) {
                    return;
                }
                this.commit_files_state = match result {
                    Ok(files) => CommitFilesState::Ready(files),
                    Err(error) => CommitFilesState::Error(error.to_string()),
                };
                this._commit_files_task = None;
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn selected_worktree_info(&self) -> Option<&ObservedWorktree> {
        let path = self.selected_worktree.as_deref()?;
        self.snapshot.worktrees.iter().find(|w| w.path == path)
    }

    fn worktree_display_name(&self, worktree: Option<&str>) -> Option<String> {
        let path = worktree?;
        if let Some(wt) = self.snapshot.worktrees.iter().find(|w| w.path == path) {
            return Some(worktree_display_labels(&wt.name, wt.branch.as_deref()).0);
        }
        std::path::Path::new(path)
            .file_name()
            .and_then(|n| n.to_str())
            .map(ToString::to_string)
            .or_else(|| Some(path.to_string()))
    }

    fn reconcile_selected_worktree(&mut self) {
        let Some(selected) = self.selected_worktree.as_deref() else {
            return;
        };
        if self.snapshot.worktrees.is_empty() {
            return;
        }
        let still_present = self
            .snapshot
            .worktrees
            .iter()
            .any(|w| w.path == selected && !w.is_current);
        if !still_present {
            self.selected_worktree = None;
            self.worktree_tree_for = None;
            self.worktree_tree_state = WorktreeTreeState::Idle;
            self.worktree_tree_pending_refresh = false;
            self._worktree_tree_task = None;
        }
    }

    fn refresh_active_inspectors(&mut self, cx: &mut Context<Self>) {
        let inspector_open = matches!(self.inspector, Some(InspectorPanel::WorkingFiles));
        let drawer_watches_linked_wt = self.diff_drawer.as_ref().is_some_and(|d| {
            matches!(
                &d.target,
                ObserveDiffTarget::WorkingTree {
                    worktree: Some(_),
                    ..
                }
            )
        });
        let drawer_watches_branch_net = self
            .diff_drawer
            .as_ref()
            .is_some_and(|d| matches!(&d.target, ObserveDiffTarget::BranchNetFile { .. }));

        if self.selected_worktree.is_some() && (inspector_open || drawer_watches_linked_wt) {
            self.load_selected_worktree_tree(true, cx);
        }
        if (inspector_open && self.inspector_tab == ChangesInspectorTab::BranchNet)
            || drawer_watches_branch_net
        {
            self.load_branch_net_diff(true, cx);
        }
    }

    pub fn select_worktree(&mut self, worktree: Option<String>, cx: &mut Context<Self>) {
        self.select_worktree_with_tab(worktree, None, cx);
    }

    fn select_worktree_with_tab(
        &mut self,
        worktree: Option<String>,
        preferred_tab: Option<ChangesInspectorTab>,
        cx: &mut Context<Self>,
    ) {
        let normalized = worktree.and_then(|path| {
            let is_primary = self
                .snapshot
                .worktrees
                .iter()
                .find(|w| w.path == path)
                .is_some_and(|w| w.is_current);
            if is_primary { None } else { Some(path) }
        });
        let changed = self.selected_worktree != normalized;
        self.selected_worktree = normalized;
        self.worktree_popover_open = false;
        self.filter_popover_open = false;
        self.inspector = Some(InspectorPanel::WorkingFiles);
        if let Some(tab) = preferred_tab {
            self.inspector_tab = tab;
        }
        if changed {
            // Reset explicit base when switching between worktrees so default base is picked cleanly.
            self.selected_base_ref = None;
            self.branch_net_visible_limit = BRANCH_NET_VISIBLE_PAGE_SIZE;
        }
        if self.selected_worktree.is_some() {
            self.load_selected_worktree_tree(changed, cx);
        }
        if self.inspector_tab == ChangesInspectorTab::BranchNet {
            self.load_branch_net_diff(changed, cx);
        }
        cx.notify();
    }

    pub fn open_branch_diff(&mut self, cx: &mut Context<Self>) {
        self.worktree_popover_open = false;
        self.filter_popover_open = false;
        self.inspector = Some(InspectorPanel::WorkingFiles);
        self.inspector_tab = ChangesInspectorTab::BranchNet;
        if self.selected_worktree.is_some() {
            self.load_selected_worktree_tree(false, cx);
        }
        self.load_branch_net_diff(false, cx);
        cx.notify();
    }

    pub fn set_worktree_popover_open(&mut self, open: bool, cx: &mut Context<Self>) {
        self.worktree_popover_open = open;
        if open {
            self.filter_popover_open = false;
        }
        cx.notify();
    }

    pub fn open_working_tree_tab(&mut self, cx: &mut Context<Self>) {
        self.worktree_popover_open = false;
        self.filter_popover_open = false;
        self.inspector = Some(InspectorPanel::WorkingFiles);
        self.inspector_tab = ChangesInspectorTab::WorkingTree;
        if self.selected_worktree.is_some() {
            self.load_selected_worktree_tree(false, cx);
        }
        cx.notify();
    }

    pub fn open_first_branch_diff_file(&mut self, cx: &mut Context<Self>) {
        let Some((base_ref, first_file, worktree)) = (match &self.branch_diff_state {
            BranchDiffState::Ready(diff) => diff.files.first().cloned().map(|f| {
                (
                    diff.base_ref.clone(),
                    f,
                    self.branch_diff_key.as_ref().and_then(|(wt, _)| wt.clone()),
                )
            }),
            _ => None,
        }) else {
            return;
        };
        self.open_branch_net_file_diff(&base_ref, &first_file, worktree, cx);
    }

    fn toggle_branch_diff_inspector(&mut self, cx: &mut Context<Self>) {
        if matches!(self.inspector, Some(InspectorPanel::WorkingFiles))
            && self.inspector_tab == ChangesInspectorTab::BranchNet
        {
            self.inspector = None;
            cx.notify();
        } else {
            self.open_branch_diff(cx);
        }
    }

    fn set_inspector_tab(&mut self, tab: ChangesInspectorTab, cx: &mut Context<Self>) {
        self.inspector_tab = tab;
        match tab {
            ChangesInspectorTab::WorkingTree => {
                if self.selected_worktree.is_some() {
                    self.load_selected_worktree_tree(false, cx);
                }
            }
            ChangesInspectorTab::BranchNet => {
                self.load_branch_net_diff(false, cx);
            }
        }
        cx.notify();
    }

    fn set_branch_diff_base(&mut self, base_ref: String, cx: &mut Context<Self>) {
        self.selected_base_ref = Some(base_ref);
        self.branch_net_visible_limit = BRANCH_NET_VISIBLE_PAGE_SIZE;
        self.load_branch_net_diff(true, cx);
        cx.notify();
    }

    fn load_selected_worktree_tree(&mut self, force: bool, cx: &mut Context<Self>) {
        let Some(wt_path) = self.selected_worktree.clone() else {
            return;
        };
        let same_target = self.worktree_tree_for.as_deref() == Some(wt_path.as_str());
        if !force
            && same_target
            && matches!(
                self.worktree_tree_state,
                WorktreeTreeState::Ready(_) | WorktreeTreeState::Loading
            )
        {
            return;
        }
        // Coalesce burst refresh events while a load for the same worktree is already in flight.
        if force && same_target && self._worktree_tree_task.is_some() {
            self.worktree_tree_pending_refresh = true;
            return;
        }
        self.worktree_tree_pending_refresh = false;
        self.worktree_tree_for = Some(wt_path.clone());
        if !same_target || !matches!(self.worktree_tree_state, WorktreeTreeState::Ready(_)) {
            self.worktree_tree_state = WorktreeTreeState::Loading;
        }

        let source = Arc::clone(&self.source);
        let requested_wt = wt_path.clone();
        let read = cx.background_spawn(async move { source.worktree_working_tree(&requested_wt) });
        self._worktree_tree_task = Some(cx.spawn(async move |this, cx| {
            let result = read.await;
            let _ = this.update(cx, |this, cx| {
                if this.worktree_tree_for.as_deref() != Some(wt_path.as_str()) {
                    return;
                }
                match result {
                    Ok(tree) => {
                        let open_match = this.diff_drawer.as_ref().and_then(|d| match &d.target {
                            ObserveDiffTarget::WorkingTree {
                                path,
                                staged,
                                worktree: Some(wt),
                                ..
                            } if wt == &wt_path => Some((path.clone(), *staged)),
                            _ => None,
                        });
                        let prev_entry = match &this.worktree_tree_state {
                            WorktreeTreeState::Ready(prev) => {
                                open_match.as_ref().and_then(|(p, _)| {
                                    prev.files.iter().find(|f| &f.path == p).cloned()
                                })
                            }
                            _ => None,
                        };
                        let next_entry = open_match
                            .as_ref()
                            .and_then(|(p, _)| tree.files.iter().find(|f| &f.path == p).cloned());
                        let should_refresh_drawer =
                            open_match.is_some() && (force || prev_entry != next_entry);

                        this.worktree_tree_state = WorktreeTreeState::Ready(tree);
                        if should_refresh_drawer && let Some((path, staged)) = open_match {
                            if let Some(entry) = next_entry {
                                let effective_staged = if entry.staged && entry.unstaged {
                                    staged
                                } else {
                                    entry.staged && !entry.unstaged
                                };
                                this.open_working_file_diff_for(
                                    &entry,
                                    effective_staged,
                                    Some(wt_path.clone()),
                                    cx,
                                );
                                if let Some(drawer) = this.diff_drawer.as_mut() {
                                    drawer.last_live_refresh = Some(Instant::now());
                                }
                            } else {
                                if let Some(drawer) = this.diff_drawer.as_mut() {
                                    drawer.additions = 0;
                                    drawer.deletions = 0;
                                    drawer.both_sides = false;
                                    drawer.payload = Some(DiffPayload::default());
                                    drawer.loading = false;
                                    drawer.last_live_refresh = Some(Instant::now());
                                }
                                this.diff_viewer.update(cx, |viewer, cx| {
                                    viewer.set_diff("", path, cx);
                                });
                            }
                        }
                    }
                    Err(error) => {
                        this.worktree_tree_state = WorktreeTreeState::Error(error.to_string());
                    }
                }
                this._worktree_tree_task = None;
                if std::mem::take(&mut this.worktree_tree_pending_refresh) {
                    this.load_selected_worktree_tree(true, cx);
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn load_branch_net_diff(&mut self, force: bool, cx: &mut Context<Self>) {
        let key = (
            self.selected_worktree.clone(),
            self.selected_base_ref.clone(),
        );
        let same_key = self.branch_diff_key.as_ref() == Some(&key);
        if !force
            && same_key
            && matches!(
                self.branch_diff_state,
                BranchDiffState::Ready(_) | BranchDiffState::Loading
            )
        {
            return;
        }
        // Coalesce burst refresh events while a net branch diff for the same key is already in flight.
        if force && same_key && self._branch_diff_task.is_some() {
            self.branch_diff_pending_refresh = true;
            return;
        }
        self.branch_diff_pending_refresh = false;
        self.branch_diff_key = Some(key.clone());
        if !same_key || !matches!(self.branch_diff_state, BranchDiffState::Ready(_)) {
            self.branch_diff_state = BranchDiffState::Loading;
        }

        let source = Arc::clone(&self.source);
        let (worktree, base_ref) = key.clone();
        let read = cx.background_spawn(async move {
            source.branch_net_diff(base_ref.as_deref(), worktree.as_deref())
        });
        self._branch_diff_task = Some(cx.spawn(async move |this, cx| {
            let result = read.await;
            let _ = this.update(cx, |this, cx| {
                if this.branch_diff_key.as_ref() != Some(&key) {
                    return;
                }
                match result {
                    Ok(diff) => {
                        let open_match = this.diff_drawer.as_ref().and_then(|d| match &d.target {
                            ObserveDiffTarget::BranchNetFile {
                                base_ref: open_base,
                                path,
                                worktree: open_wt,
                                ..
                            } if open_wt == &key.0 && open_base == &diff.base_ref => {
                                Some(path.clone())
                            }
                            _ => None,
                        });
                        let prev_entry = match &this.branch_diff_state {
                            BranchDiffState::Ready(prev) => open_match
                                .as_ref()
                                .and_then(|p| prev.files.iter().find(|f| &f.path == p).cloned()),
                            _ => None,
                        };
                        let next_entry = open_match
                            .as_ref()
                            .and_then(|p| diff.files.iter().find(|f| &f.path == p).cloned());
                        let should_refresh_drawer =
                            open_match.is_some() && (force || prev_entry != next_entry);
                        let base_name = diff.base_ref.clone();

                        this.branch_diff_state = BranchDiffState::Ready(diff);
                        if should_refresh_drawer && let Some(path) = open_match {
                            if let Some(entry) = next_entry {
                                this.open_branch_net_file_diff(
                                    &base_name,
                                    &entry,
                                    key.0.clone(),
                                    cx,
                                );
                                if let Some(drawer) = this.diff_drawer.as_mut() {
                                    drawer.last_live_refresh = Some(Instant::now());
                                }
                            } else {
                                if let Some(drawer) = this.diff_drawer.as_mut() {
                                    drawer.additions = 0;
                                    drawer.deletions = 0;
                                    drawer.payload = Some(DiffPayload::default());
                                    drawer.loading = false;
                                    drawer.last_live_refresh = Some(Instant::now());
                                }
                                this.diff_viewer.update(cx, |viewer, cx| {
                                    viewer.set_diff("", path, cx);
                                });
                            }
                        }
                    }
                    Err(error) => {
                        this.branch_diff_state = BranchDiffState::Error(error.to_string());
                    }
                }
                this._branch_diff_task = None;
                if std::mem::take(&mut this.branch_diff_pending_refresh) {
                    this.load_branch_net_diff(true, cx);
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn open_working_files_inspector(&mut self, cx: &mut Context<Self>) {
        if matches!(self.inspector, Some(InspectorPanel::WorkingFiles))
            && self.selected_worktree.is_none()
            && self.inspector_tab == ChangesInspectorTab::WorkingTree
        {
            self.inspector = None;
        } else {
            self.selected_worktree = None;
            self.inspector_tab = ChangesInspectorTab::WorkingTree;
            self.inspector = Some(InspectorPanel::WorkingFiles);
        }
        cx.notify();
    }

    fn open_working_file_diff(
        &mut self,
        entry: &WorkingFileEntry,
        staged: bool,
        cx: &mut Context<Self>,
    ) {
        self.open_working_file_diff_for(entry, staged, None, cx);
    }

    fn open_working_file_diff_for(
        &mut self,
        entry: &WorkingFileEntry,
        staged: bool,
        worktree: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let wt_label = self.worktree_display_name(worktree.as_deref());
        let target = ObserveDiffTarget::WorkingTree {
            path: entry.path.clone(),
            staged,
            untracked: entry.untracked,
            worktree,
        };
        let (additions, deletions) = if entry.staged && entry.unstaged {
            if staged {
                (entry.staged_additions, entry.staged_deletions)
            } else {
                (entry.unstaged_additions, entry.unstaged_deletions)
            }
        } else {
            (entry.additions, entry.deletions)
        };
        let side_label = if entry.untracked {
            "Untracked"
        } else if staged {
            "Staged"
        } else {
            "Unstaged"
        };
        let subtitle = match wt_label {
            Some(wt_name) => format!("Worktree {wt_name} · {side_label}"),
            None => format!("Working Changes · {side_label}"),
        };
        self.open_diff_drawer(
            DiffDrawerState {
                target,
                path: entry.path.clone(),
                status: entry.status.clone(),
                subtitle,
                additions,
                deletions,
                both_sides: entry.staged && entry.unstaged,
                loading: true,
                payload: None,
                error: None,
                last_live_refresh: None,
            },
            cx,
        );
    }

    fn open_branch_net_file_diff(
        &mut self,
        base_ref: &str,
        entry: &NetBranchFileChange,
        worktree: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let wt_label = self.worktree_display_name(worktree.as_deref());
        let target = ObserveDiffTarget::BranchNetFile {
            base_ref: base_ref.to_string(),
            path: entry.path.clone(),
            untracked: entry.untracked,
            worktree,
        };
        let dirty_suffix = if entry.in_working_tree {
            " · includes working tree"
        } else {
            ""
        };
        let subtitle = match wt_label {
            Some(wt_name) => format!("Worktree {wt_name} · Branch vs {base_ref}{dirty_suffix}"),
            None => format!("Branch vs {base_ref}{dirty_suffix}"),
        };
        self.open_diff_drawer(
            DiffDrawerState {
                target,
                path: entry.path.clone(),
                status: entry.status.clone(),
                subtitle,
                additions: entry.additions,
                deletions: entry.deletions,
                both_sides: false,
                loading: true,
                payload: None,
                error: None,
                last_live_refresh: None,
            },
            cx,
        );
    }

    fn open_commit_file_diff(
        &mut self,
        commit_hash: &str,
        short_hash: &str,
        file: &FileChange,
        cx: &mut Context<Self>,
    ) {
        let target = ObserveDiffTarget::CommitFile {
            commit_hash: commit_hash.to_string(),
            path: file.path.clone(),
        };
        self.open_diff_drawer(
            DiffDrawerState {
                target,
                path: file.path.clone(),
                status: file.status.clone(),
                subtitle: format!("Commit {short_hash}"),
                additions: file.additions,
                deletions: file.deletions,
                both_sides: false,
                loading: true,
                payload: None,
                error: None,
                last_live_refresh: None,
            },
            cx,
        );
    }

    fn open_diff_drawer(&mut self, drawer: DiffDrawerState, cx: &mut Context<Self>) {
        self.diff_drawer = Some(drawer);
        self.reload_diff_drawer(cx);
    }

    fn reload_diff_drawer(&mut self, cx: &mut Context<Self>) {
        let Some(drawer) = self.diff_drawer.as_mut() else {
            return;
        };
        drawer.loading = true;
        drawer.error = None;
        let target = drawer.target.clone();
        let path = drawer.path.clone();
        let options = DiffOptions {
            ignore_whitespace: self.ignore_whitespace,
            whole_file: self.whole_file,
        };
        self.diff_generation = self.diff_generation.wrapping_add(1);
        let generation = self.diff_generation;

        let source = Arc::clone(&self.source);
        let read = cx.background_spawn(async move { source.file_diff(&target, &options) });
        self._diff_task = Some(cx.spawn(async move |this, cx| {
            let result = read.await;
            let _ = this.update(cx, |this, cx| {
                if this.diff_generation != generation {
                    return;
                }
                let Some(drawer) = this.diff_drawer.as_mut() else {
                    return;
                };
                drawer.loading = false;
                match result {
                    Ok(payload) => {
                        let diff_text: SharedString = payload.diff.clone().into();
                        let file_path: SharedString = path.clone().into();
                        let mode = this.diff_view_mode;
                        this.diff_viewer.update(cx, |viewer, cx| {
                            viewer.set_hunk_action(None, cx);
                            viewer.set_hunk_buttons(false, cx);
                            viewer.set_view_mode(mode, cx);
                            viewer.set_diff(diff_text, file_path, cx);
                        });
                        drawer.payload = Some(payload);
                        drawer.error = None;
                    }
                    Err(error) => {
                        drawer.payload = None;
                        drawer.error = Some(error.to_string());
                    }
                }
                this._diff_task = None;
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn maybe_refresh_open_working_diff(
        &mut self,
        changed_paths: &HashSet<String>,
        cx: &mut Context<Self>,
    ) {
        let should_reload = self.diff_drawer.as_ref().and_then(|drawer| {
            if let ObserveDiffTarget::WorkingTree {
                path,
                staged,
                worktree: None,
                ..
            } = &drawer.target
                && changed_paths.contains(path)
            {
                return Some((path.clone(), *staged));
            }
            None
        });
        if let Some((path, staged)) = should_reload {
            if let Some(entry) = self
                .snapshot
                .working_tree
                .files
                .iter()
                .find(|f| f.path == path)
                .cloned()
            {
                let effective_staged = if entry.staged && entry.unstaged {
                    staged
                } else {
                    entry.staged && !entry.unstaged
                };
                self.open_working_file_diff(&entry, effective_staged, cx);
                if let Some(drawer) = self.diff_drawer.as_mut() {
                    drawer.last_live_refresh = Some(Instant::now());
                }
            } else {
                // File became clean; keep drawer open with empty diff payload.
                if let Some(drawer) = self.diff_drawer.as_mut() {
                    drawer.additions = 0;
                    drawer.deletions = 0;
                    drawer.both_sides = false;
                    drawer.payload = Some(DiffPayload::default());
                    drawer.loading = false;
                    drawer.last_live_refresh = Some(Instant::now());
                }
                self.diff_viewer.update(cx, |viewer, cx| {
                    viewer.set_diff("", path, cx);
                });
            }
        }
    }

    fn diff_sibling_files(&self) -> Vec<DiffSiblingFile> {
        let Some(drawer) = self.diff_drawer.as_ref() else {
            return Vec::new();
        };
        match &drawer.target {
            ObserveDiffTarget::WorkingTree { worktree: None, .. } => self
                .snapshot
                .working_tree
                .files
                .iter()
                .map(|entry| DiffSiblingFile {
                    path: entry.path.clone(),
                    status: entry.status.clone(),
                    additions: entry.additions,
                    deletions: entry.deletions,
                })
                .collect(),
            ObserveDiffTarget::WorkingTree {
                worktree: Some(wt), ..
            } => {
                if self.worktree_tree_for.as_deref() == Some(wt.as_str())
                    && let WorktreeTreeState::Ready(tree) = &self.worktree_tree_state
                {
                    tree.files
                        .iter()
                        .map(|entry| DiffSiblingFile {
                            path: entry.path.clone(),
                            status: entry.status.clone(),
                            additions: entry.additions,
                            deletions: entry.deletions,
                        })
                        .collect()
                } else {
                    Vec::new()
                }
            }
            ObserveDiffTarget::BranchNetFile {
                base_ref, worktree, ..
            } => {
                if self
                    .branch_diff_key
                    .as_ref()
                    .is_some_and(|(wt, _)| wt == worktree)
                    && let BranchDiffState::Ready(diff) = &self.branch_diff_state
                    && diff.base_ref == *base_ref
                {
                    diff.files
                        .iter()
                        .map(|entry| DiffSiblingFile {
                            path: entry.path.clone(),
                            status: entry.status.clone(),
                            additions: entry.additions,
                            deletions: entry.deletions,
                        })
                        .collect()
                } else {
                    Vec::new()
                }
            }
            ObserveDiffTarget::CommitFile { commit_hash, .. } => {
                if self.commit_files_for.as_deref() == Some(commit_hash.as_str())
                    && let CommitFilesState::Ready(files) = &self.commit_files_state
                {
                    files
                        .iter()
                        .map(|file| DiffSiblingFile {
                            path: file.path.clone(),
                            status: file.status.clone(),
                            additions: file.additions,
                            deletions: file.deletions,
                        })
                        .collect()
                } else {
                    Vec::new()
                }
            }
        }
    }

    fn open_diff_sibling(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(target) = self.diff_drawer.as_ref().map(|d| d.target.clone()) else {
            return;
        };
        match target {
            ObserveDiffTarget::WorkingTree { worktree: None, .. } => {
                if let Some(entry) = self.snapshot.working_tree.files.get(index).cloned() {
                    let prefer_staged = entry.staged && !entry.unstaged;
                    self.open_working_file_diff(&entry, prefer_staged, cx);
                }
            }
            ObserveDiffTarget::WorkingTree {
                worktree: Some(wt), ..
            } => {
                if self.worktree_tree_for.as_deref() == Some(wt.as_str())
                    && let WorktreeTreeState::Ready(tree) = &self.worktree_tree_state
                    && let Some(entry) = tree.files.get(index).cloned()
                {
                    let prefer_staged = entry.staged && !entry.unstaged;
                    self.open_working_file_diff_for(&entry, prefer_staged, Some(wt), cx);
                }
            }
            ObserveDiffTarget::BranchNetFile {
                base_ref, worktree, ..
            } => {
                if self
                    .branch_diff_key
                    .as_ref()
                    .is_some_and(|(wt, _)| wt == &worktree)
                    && let BranchDiffState::Ready(diff) = &self.branch_diff_state
                    && diff.base_ref == base_ref
                    && let Some(entry) = diff.files.get(index).cloned()
                {
                    self.open_branch_net_file_diff(&base_ref, &entry, worktree, cx);
                }
            }
            ObserveDiffTarget::CommitFile { commit_hash, .. } => {
                if self.commit_files_for.as_deref() == Some(commit_hash.as_str())
                    && let CommitFilesState::Ready(files) = &self.commit_files_state
                    && let Some(file) = files.get(index).cloned()
                {
                    let short_hash = self
                        .scene
                        .commits
                        .iter()
                        .find(|c| c.full_hash == commit_hash)
                        .map(|c| c.hash.clone())
                        .unwrap_or_else(|| commit_hash.chars().take(7).collect());
                    self.open_commit_file_diff(&commit_hash, &short_hash, &file, cx);
                }
            }
        }
    }

    fn step_diff_sibling(&mut self, delta: isize, cx: &mut Context<Self>) {
        let siblings = self.diff_sibling_files();
        let Some(current_path) = self.diff_drawer.as_ref().map(|d| d.path.as_str()) else {
            return;
        };
        let current_idx = siblings.iter().position(|f| f.path == current_path);
        if let Some(next_idx) = cycle_sibling_index(current_idx, siblings.len(), delta) {
            self.open_diff_sibling(next_idx, cx);
        }
    }

    fn toggle_diff_presentation(&mut self, cx: &mut Context<Self>) {
        self.diff_presentation = self.diff_presentation.toggle();
        cx.notify();
    }

    fn switch_drawer_working_side(&mut self, staged: bool, cx: &mut Context<Self>) {
        let target_info = self.diff_drawer.as_ref().and_then(|d| match &d.target {
            ObserveDiffTarget::WorkingTree { path, worktree, .. } => {
                Some((path.clone(), worktree.clone()))
            }
            _ => None,
        });
        if let Some((path, worktree)) = target_info {
            let entry = match &worktree {
                None => self
                    .snapshot
                    .working_tree
                    .files
                    .iter()
                    .find(|f| f.path == path)
                    .cloned(),
                Some(wt) => {
                    if self.worktree_tree_for.as_deref() == Some(wt.as_str())
                        && let WorktreeTreeState::Ready(tree) = &self.worktree_tree_state
                    {
                        tree.files.iter().find(|f| f.path == path).cloned()
                    } else {
                        None
                    }
                }
            };
            if let Some(entry) = entry {
                self.open_working_file_diff_for(&entry, staged, worktree, cx);
            }
        }
    }

    fn handle_key_down(
        &mut self,
        event: &KeyDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.keystroke.modifiers.control
            || event.keystroke.modifiers.platform
            || event.keystroke.modifiers.alt
        {
            return;
        }
        match event.keystroke.key.as_str() {
            "0" => {
                cx.stop_propagation();
                self.center_on_head(cx);
            }
            "+" | "=" => {
                cx.stop_propagation();
                self.zoom_step(1.2, cx);
            }
            "-" | "_" => {
                cx.stop_propagation();
                self.zoom_step(1.0 / 1.2, cx);
            }
            "z" => {
                cx.stop_propagation();
                cx.emit(CanvasViewEvent::ToggleZenMode);
            }
            "h" => {
                cx.stop_propagation();
                self.toggle_orientation(cx);
            }
            "f" => {
                cx.stop_propagation();
                self.filter_popover_open = !self.filter_popover_open;
                if self.filter_popover_open {
                    self.worktree_popover_open = false;
                }
                cx.notify();
            }
            "w" if self.snapshot.worktrees.len() > 1 || self.selected_worktree.is_some() => {
                cx.stop_propagation();
                self.worktree_popover_open = !self.worktree_popover_open;
                if self.worktree_popover_open {
                    self.filter_popover_open = false;
                }
                cx.notify();
            }
            "b" => {
                cx.stop_propagation();
                self.toggle_branch_diff_inspector(cx);
            }
            "r" if !self.manual_offsets.is_empty() => {
                cx.stop_propagation();
                self.reset_manual_layout(cx);
            }
            "d" if self.diff_drawer.is_some() => {
                cx.stop_propagation();
                self.toggle_diff_presentation(cx);
            }
            "down" | "j" if self.diff_drawer.is_some() => {
                cx.stop_propagation();
                self.step_diff_sibling(1, cx);
            }
            "up" | "k" if self.diff_drawer.is_some() => {
                cx.stop_propagation();
                self.step_diff_sibling(-1, cx);
            }
            "escape" => {
                if self.drag_target.is_some() {
                    cx.stop_propagation();
                    self.drag_target = None;
                    self.drag_moved = false;
                    self.suppress_next_click = false;
                    cx.notify();
                } else if self.diff_drawer.is_some() {
                    cx.stop_propagation();
                    self.diff_drawer = None;
                    cx.notify();
                } else if self.worktree_popover_open {
                    cx.stop_propagation();
                    self.worktree_popover_open = false;
                    cx.notify();
                } else if self.filter_popover_open {
                    cx.stop_propagation();
                    self.filter_popover_open = false;
                    cx.notify();
                } else if self.inspector.is_some() {
                    cx.stop_propagation();
                    self.inspector = None;
                    cx.notify();
                } else if self.highlighted_branch.is_some() {
                    cx.stop_propagation();
                    self.highlighted_branch = None;
                    cx.notify();
                } else if self.zen_mode {
                    cx.stop_propagation();
                    cx.emit(CanvasViewEvent::ToggleZenMode);
                }
            }
            _ => {}
        }
    }

    fn is_commit_dimmed(&self, full_hash: &str) -> bool {
        self.active_branch_highlight()
            .is_some_and(|h| !h.lineage.contains(full_hash))
    }

    // -----------------------------------------------------------------------
    // Vector Canvas Painting (dot grid, Bézier edges, wires, dots, ripples)
    // -----------------------------------------------------------------------

    fn render_vector_canvas(&self, now: Instant, cx: &mut Context<Self>) -> AnyElement {
        let palette = *cx.palette();
        let camera = self.camera;
        let scene = self.scene.clone();
        let show_commit_details = self.filter.show_commit_details;
        let manual_offsets = self.manual_offsets.clone();
        let viewport_cell = Rc::clone(&self.viewport_bounds);
        let highlighted = self.active_branch_highlight().cloned();
        let wire_phase = self.animator.wire_flow_phase(now);
        let view_entity = cx.entity().clone();

        // Pre-resolve colors and animation states for the paint closure.
        let edge_colors: Vec<Hsla> = scene
            .edges
            .iter()
            .map(|e| resolve_color(&e.color_spec, cx))
            .collect();
        let commit_colors: Vec<(Hsla, Option<f32>)> = scene
            .commits
            .iter()
            .map(|c| {
                (
                    resolve_color(&c.color_spec, cx),
                    self.animator.crystallize_progress(&c.full_hash, now),
                )
            })
            .collect();
        let sat_glows: Vec<Option<(FileDeltaKind, f32)>> = scene
            .working_hub
            .satellites
            .iter()
            .map(|sat| self.animator.file_glow(&sat.path, now))
            .collect();

        canvas(
            move |bounds, _, _| {
                viewport_cell.set(bounds);
                bounds
            },
            move |bounds, _, window, _| {
                // Global Capture-phase mouse tracking for camera panning and draggable
                // canvas nodes. Always registered (not gated on `dragging`) and in
                // `DispatchPhase::Capture` so fast same-frame releases on Windows and
                // card `.on_click` `stop_propagation()` calls can NEVER swallow MouseUp
                // and leave a dragged card stuck to the cursor.
                let entity_move = view_entity.clone();
                window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, cx| {
                    if phase != DispatchPhase::Capture {
                        return;
                    }
                    entity_move.update(cx, |this, cx| {
                        let Some(target) = this.drag_target.clone() else {
                            return;
                        };
                        // Safety valve: if left button is no longer held (e.g. user
                        // released outside the window), release drag immediately.
                        if event.pressed_button != Some(MouseButton::Left) {
                            this.drag_target = None;
                            this.drag_moved = false;
                            cx.notify();
                            return;
                        }
                        let total_dx = f32::from(event.position.x - this.drag_start_pos.x);
                        let total_dy = f32::from(event.position.y - this.drag_start_pos.y);
                        if !this.drag_moved && total_dx.hypot(total_dy) < DRAG_THRESHOLD_PX {
                            return;
                        }
                        let dx = f32::from(event.position.x - this.drag_last_pos.x);
                        let dy = f32::from(event.position.y - this.drag_last_pos.y);
                        if dx.abs() > 0.25 || dy.abs() > 0.25 {
                            this.drag_moved = true;
                            this.drag_last_pos = event.position;
                            let zoom = this.camera.zoom.max(0.05);
                            match target {
                                CanvasDragTarget::Pan => {
                                    this.camera.pan_by(dx, dy);
                                }
                                CanvasDragTarget::Commit(hash) => {
                                    this.suppress_next_click = true;
                                    this.manual_offsets.translate_commit(
                                        &hash,
                                        dx / zoom,
                                        dy / zoom,
                                    );
                                    this.rebuild_scene();
                                }
                                CanvasDragTarget::WorkingHub => {
                                    this.suppress_next_click = true;
                                    this.manual_offsets.translate_hub(dx / zoom, dy / zoom);
                                    this.rebuild_scene();
                                }
                                CanvasDragTarget::Satellite(path) => {
                                    this.suppress_next_click = true;
                                    this.manual_offsets.translate_satellite(
                                        &path,
                                        dx / zoom,
                                        dy / zoom,
                                    );
                                    this.rebuild_scene();
                                }
                                CanvasDragTarget::FileList => {
                                    this.suppress_next_click = true;
                                    this.manual_offsets
                                        .translate_file_list(dx / zoom, dy / zoom);
                                    this.rebuild_scene();
                                }
                                CanvasDragTarget::Worktree(path) => {
                                    this.suppress_next_click = true;
                                    this.manual_offsets.translate_worktree(
                                        &path,
                                        dx / zoom,
                                        dy / zoom,
                                    );
                                    this.rebuild_scene();
                                }
                            }
                            cx.notify();
                        }
                    });
                });

                let entity_up = view_entity.clone();
                window.on_mouse_event(move |event: &MouseUpEvent, phase, _, cx| {
                    if phase != DispatchPhase::Capture || event.button != MouseButton::Left {
                        return;
                    }
                    entity_up.update(cx, |this, cx| {
                        if let Some(target) = this.drag_target.take() {
                            let was_click = !this.drag_moved;
                            this.drag_moved = false;
                            if was_click && matches!(target, CanvasDragTarget::Pan) {
                                if this.filter_popover_open {
                                    this.filter_popover_open = false;
                                }
                                if this.worktree_popover_open {
                                    this.worktree_popover_open = false;
                                }
                                if this.highlighted_branch.is_some() {
                                    this.highlighted_branch = None;
                                }
                            }
                            cx.notify();
                        }
                    });
                });

                window.with_content_mask(Some(ContentMask { bounds }), |window| {
                    let vw = f32::from(bounds.size.width);
                    let vh = f32::from(bounds.size.height);
                    if vw <= 1.0 || vh <= 1.0 {
                        return;
                    }

                    let to_screen = |world: (f32, f32)| -> Point<Pixels> {
                        let (sx, sy) = camera.world_to_screen(world);
                        point(bounds.origin.x + px(sx), bounds.origin.y + px(sy))
                    };
                    let world_viewport = camera.visible_world_rect((vw, vh)).expanded(160.0);

                    // 1. Architectural Dot Grid
                    let mut grid_step = 28.0 * camera.zoom;
                    while grid_step < 18.0 {
                        grid_step *= 2.0;
                    }
                    let offset_x = camera.pan_x.rem_euclid(grid_step);
                    let offset_y = camera.pan_y.rem_euclid(grid_step);
                    let dot_color = with_alpha(palette.border_control, 0.22);
                    let dot_size = if camera.zoom >= 1.1 { 2.0 } else { 1.5 };
                    let mut y = offset_y;
                    while y < vh {
                        let mut x = offset_x;
                        while x < vw {
                            window.paint_quad(quad(
                                Bounds::new(
                                    point(bounds.origin.x + px(x), bounds.origin.y + px(y)),
                                    size(px(dot_size), px(dot_size)),
                                ),
                                px(dot_size * 0.5),
                                dot_color,
                                px(0.0),
                                transparent_black(),
                                BorderStyle::Solid,
                            ));
                            x += grid_step;
                        }
                        y += grid_step;
                    }

                    // 2. Card-Aware Corridor-Routed Branch Edges (viewport-culled)
                    let base_stroke = (2.2 * camera.zoom).clamp(1.25, 3.6);
                    for (idx, edge) in scene.edges.iter().enumerate() {
                        if !edge.bounds().intersects(&world_viewport) {
                            continue;
                        }
                        let in_focus = highlighted.as_ref().is_none_or(|h| {
                            h.lineage.contains(&edge.from_hash) && h.lineage.contains(&edge.to_hash)
                        });
                        let alpha = if in_focus { 0.92 } else { 0.14 };
                        let color = with_alpha(edge_colors[idx], alpha);

                        let p_from = to_screen(edge.from);
                        let trace_edge = |builder: &mut PathBuilder| {
                            builder.move_to(p_from);
                            for seg in &edge.segments {
                                match *seg {
                                    EdgeSegment::LineTo(p) => builder.line_to(to_screen(p)),
                                    EdgeSegment::CubicTo { to, ctrl1, ctrl2 } => {
                                        builder.cubic_bezier_to(
                                            to_screen(to),
                                            to_screen(ctrl1),
                                            to_screen(ctrl2),
                                        );
                                    }
                                }
                            }
                        };

                        // Subtle ambient glow under active/HEAD lane edges
                        if in_focus && (edge.lane == 0 || highlighted.is_some()) {
                            let mut glow = PathBuilder::stroke(px(base_stroke * 2.6));
                            trace_edge(&mut glow);
                            if let Ok(path) = glow.build() {
                                window.paint_path(path, with_alpha(edge_colors[idx], 0.14));
                            }
                        }

                        let mut stroke = PathBuilder::stroke(px(base_stroke));
                        trace_edge(&mut stroke);
                        if let Ok(path) = stroke.build() {
                            window.paint_path(path, color);
                        }
                    }

                    // 3. Animated Dashed Live Cubic Bézier Wire: HEAD -> Working Tree Hub
                    let (wire_start_w, wire_end_w) = scene.working_hub.wire_from_head;
                    let wire_c1_w = scene.working_hub.wire_ctrl1;
                    let wire_c2_w = scene.working_hub.wire_ctrl2;
                    let wire_start = to_screen(wire_start_w);
                    let wire_end = to_screen(wire_end_w);
                    let wire_c1 = to_screen(wire_c1_w);
                    let wire_c2 = to_screen(wire_c2_w);
                    let hub_dirty = !scene.working_hub.is_clean();
                    let wire_base_color: Hsla = if hub_dirty {
                        palette.primary.into()
                    } else {
                        with_alpha(palette.muted_foreground, 0.55)
                    };

                    if hub_dirty {
                        let mut wire_glow =
                            PathBuilder::stroke(px((5.5 * camera.zoom).clamp(3.0, 8.0)));
                        wire_glow.move_to(wire_start);
                        wire_glow.cubic_bezier_to(wire_end, wire_c1, wire_c2);
                        if let Ok(path) = wire_glow.build() {
                            window.paint_path(path, with_alpha(palette.primary, 0.14));
                        }
                    }

                    let dash = (6.0 * camera.zoom).clamp(3.0, 10.0);
                    let gap = (5.0 * camera.zoom).clamp(2.5, 8.0);
                    let mut wire = PathBuilder::stroke(px((2.0 * camera.zoom).clamp(1.2, 3.0)))
                        .dash_array(&[px(dash), px(gap)]);
                    wire.move_to(wire_start);
                    wire.cubic_bezier_to(wire_end, wire_c1, wire_c2);
                    if let Ok(path) = wire.build() {
                        window.paint_path(path, wire_base_color);
                    }

                    // Active flow energy beads gliding smoothly along the cubic Bézier curve
                    if let Some(phase) = wire_phase {
                        for k in 0..3 {
                            let t = (phase + k as f32 / 3.0).fract();
                            let bead_w = eval_cubic_bezier(
                                wire_start_w,
                                wire_c1_w,
                                wire_c2_w,
                                wire_end_w,
                                t,
                            );
                            let bead_p = to_screen(bead_w);
                            let bx = bead_p.x;
                            let by = bead_p.y;
                            let bead_r = (3.5 * camera.zoom).clamp(2.0, 5.5);
                            let halo_r = bead_r * 2.4;
                            window.paint_quad(quad(
                                Bounds::new(
                                    point(bx - px(halo_r), by - px(halo_r)),
                                    size(px(halo_r * 2.0), px(halo_r * 2.0)),
                                ),
                                px(halo_r),
                                with_alpha(palette.primary, 0.25),
                                px(0.0),
                                transparent_black(),
                                BorderStyle::Solid,
                            ));
                            window.paint_quad(quad(
                                Bounds::new(
                                    point(bx - px(bead_r), by - px(bead_r)),
                                    size(px(bead_r * 2.0), px(bead_r * 2.0)),
                                ),
                                px(bead_r),
                                palette.primary,
                                px(0.0),
                                transparent_black(),
                                BorderStyle::Solid,
                            ));
                        }
                    }

                    let hub_sr = hub_screen_rect(&scene, &camera, scene.orientation);
                    let head_commit_sr = scene
                        .commits
                        .iter()
                        .find(|c| c.is_head)
                        .or_else(|| scene.commits.first())
                        .map(|c| {
                            commit_screen_rect(c, &camera, scene.orientation, show_commit_details)
                        });
                    let screen_pt = |(x, y): (f32, f32)| {
                        point(bounds.origin.x + px(x), bounds.origin.y + px(y))
                    };

                    // 4. Hub -> File Satellite delicate curved connectors & glow halos
                    if !scene.working_hub.satellites.is_empty()
                        && camera.zoom < SATELLITE_FOLD_ZOOM_THRESHOLD
                    {
                        let summary_sr = folded_satellites_summary_screen_rect(hub_sr);
                        let (exit_s, anchor_s) = screen_connector_endpoints(hub_sr, summary_sr);
                        let hub_out = screen_pt(exit_s);
                        let anchor = screen_pt(anchor_s);
                        let dx = f32::from(anchor.x - hub_out.x).abs().max(24.0);
                        let c1 = point(hub_out.x + px(dx * 0.45), hub_out.y);
                        let c2 = point(anchor.x - px(dx * 0.42), anchor.y);
                        let mut path = PathBuilder::stroke(px(1.3));
                        path.move_to(hub_out);
                        path.cubic_bezier_to(anchor, c1, c2);
                        if let Ok(built) = path.build() {
                            window.paint_path(built, with_alpha(palette.primary, 0.48));
                        }
                    } else {
                        for (idx, sat) in scene.working_hub.satellites.iter().enumerate() {
                            if !sat.rect.expanded(120.0).intersects(&world_viewport)
                                && !scene
                                    .working_hub
                                    .hub_rect
                                    .expanded(120.0)
                                    .intersects(&world_viewport)
                            {
                                continue;
                            }
                            let sat_has_offset = manual_offsets.satellites.contains_key(&sat.path);
                            let sat_sr =
                                satellite_screen_rect(sat, hub_sr, &camera, sat_has_offset);
                            let (exit_s, anchor_s) = screen_connector_endpoints(hub_sr, sat_sr);
                            let hub_out = screen_pt(exit_s);
                            let anchor = screen_pt(anchor_s);
                            let raw_dx = f32::from(anchor.x - hub_out.x);
                            let dir = if raw_dx >= 0.0 { 1.0 } else { -1.0 };
                            let dx = raw_dx.abs().max(24.0);
                            let c1 = point(hub_out.x + px(dir * dx * 0.48), hub_out.y);
                            let c2 = point(anchor.x - px(dir * dx * 0.42), anchor.y);

                            let (conn_color, conn_width) = match sat_glows[idx] {
                                Some((kind, intensity)) => {
                                    let glow_col = delta_kind_color(kind, &palette);
                                    (
                                        with_alpha(glow_col, 0.35 + 0.55 * intensity),
                                        (1.5 + 1.4 * intensity) * camera.zoom,
                                    )
                                }
                                None => (
                                    with_alpha(palette.border_control, 0.42),
                                    (1.25 * camera.zoom).clamp(0.9, 2.0),
                                ),
                            };

                            let mut path = PathBuilder::stroke(px(conn_width.clamp(1.0, 3.2)));
                            path.move_to(hub_out);
                            path.cubic_bezier_to(anchor, c1, c2);
                            if let Ok(built) = path.build() {
                                window.paint_path(built, conn_color);
                            }

                            // Soft glowing aura behind recently modified satellite cards
                            if let Some((kind, intensity)) = sat_glows[idx] {
                                let glow_col = delta_kind_color(kind, &palette);
                                let tl = screen_pt((sat_sr.x, sat_sr.y));
                                let pad = (6.0 + 8.0 * intensity) * camera.zoom;
                                window.paint_quad(quad(
                                    Bounds::new(
                                        point(tl.x - px(pad), tl.y - px(pad)),
                                        size(
                                            px(sat_sr.width + pad * 2.0),
                                            px(sat_sr.height + pad * 2.0),
                                        ),
                                    ),
                                    px((10.0 * camera.zoom).clamp(4.0, 14.0)),
                                    with_alpha(glow_col, 0.16 * intensity),
                                    px(1.5),
                                    with_alpha(glow_col, 0.42 * intensity),
                                    BorderStyle::Solid,
                                ));
                            }
                        }
                    }

                    // 4a. Hub -> Scrollable Changed Files card connector (when 6+ files)
                    if let Some(list_rect) = scene.working_hub.file_list_rect
                        && (list_rect.expanded(120.0).intersects(&world_viewport)
                            || scene
                                .working_hub
                                .hub_rect
                                .expanded(120.0)
                                .intersects(&world_viewport))
                    {
                        let has_fl_offset = manual_offsets.file_list.0.abs() >= 0.01
                            || manual_offsets.file_list.1.abs() >= 0.01;
                        let list_sr = file_list_screen_rect(
                            list_rect,
                            hub_sr,
                            head_commit_sr,
                            &camera,
                            scene.orientation,
                            has_fl_offset,
                        );
                        let (exit_s, anchor_s) = screen_connector_endpoints(hub_sr, list_sr);
                        let hub_out = screen_pt(exit_s);
                        let anchor = screen_pt(anchor_s);
                        let raw_dx = f32::from(anchor.x - hub_out.x);
                        let dir = if raw_dx >= 0.0 { 1.0 } else { -1.0 };
                        let dx = raw_dx.abs().max(24.0);
                        let c1 = point(hub_out.x + px(dir * dx * 0.48), hub_out.y);
                        let c2 = point(anchor.x - px(dir * dx * 0.42), anchor.y);
                        let mut path = PathBuilder::stroke(px((1.6 * camera.zoom).clamp(1.0, 2.4)));
                        path.move_to(hub_out);
                        path.cubic_bezier_to(anchor, c1, c2);
                        if let Ok(built) = path.build() {
                            window.paint_path(built, with_alpha(palette.primary, 0.55));
                        }
                    }

                    // 4b. Commit -> Linked Worktree Mini-Hub curved dashed connectors
                    for wt in &scene.worktree_badges {
                        if !wt.rect.expanded(120.0).intersects(&world_viewport) {
                            continue;
                        }
                        let wt_has_offset = manual_offsets.worktrees.contains_key(&wt.path);
                        let wt_sr =
                            worktree_screen_rect(wt, &camera, scene.orientation, wt_has_offset);
                        let wt_start = to_screen(wt.wire_from_commit.0);
                        let wt_start_x = f32::from(wt_start.x - bounds.origin.x);
                        let end_s = if wt_sr.center().0 <= wt_start_x {
                            (wt_sr.right(), wt_sr.center().1)
                        } else {
                            (wt_sr.x, wt_sr.center().1)
                        };
                        let wt_end = screen_pt(end_s);
                        let raw_dx = f32::from(wt_end.x - wt_start.x);
                        let dir = if raw_dx >= 0.0 { 1.0 } else { -1.0 };
                        let handle = (raw_dx.abs().max(28.0) * 0.45).min(150.0);
                        let wt_c1 = point(wt_start.x + px(dir * handle), wt_start.y);
                        let wt_c2 = point(wt_end.x - px(dir * handle), wt_end.y);
                        let wt_color: Hsla = if wt.is_clean() {
                            with_alpha(palette.info, 0.55)
                        } else {
                            with_alpha(palette.warning, 0.85)
                        };
                        let wt_dash = (5.0 * camera.zoom).clamp(3.0, 8.0);
                        let wt_gap = (4.0 * camera.zoom).clamp(2.5, 6.0);
                        let mut wt_wire =
                            PathBuilder::stroke(px((1.75 * camera.zoom).clamp(1.1, 2.6)))
                                .dash_array(&[px(wt_dash), px(wt_gap)]);
                        wt_wire.move_to(wt_start);
                        wt_wire.cubic_bezier_to(wt_end, wt_c1, wt_c2);
                        if let Ok(path) = wt_wire.build() {
                            window.paint_path(path, wt_color);
                        }
                    }

                    // 5. Commit Nodes (dots, merge rings, HEAD aura, crystallize ripple, stems)
                    let dot_r = (5.5 * camera.zoom).clamp(3.2, 8.5);
                    for (idx, commit) in scene.commits.iter().enumerate() {
                        let dot_box = CanvasRect::new(
                            commit.node_pos.0 - 48.0,
                            commit.node_pos.1 - 48.0,
                            96.0,
                            96.0,
                        );
                        if !dot_box.intersects(&world_viewport) {
                            continue;
                        }
                        let in_focus = highlighted
                            .as_ref()
                            .is_none_or(|h| h.lineage.contains(&commit.full_hash));
                        let alpha = if in_focus { 1.0 } else { 0.18 };
                        let (base_color, crystallize) = commit_colors[idx];
                        let dot_color = with_alpha(base_color, alpha);
                        let center = to_screen(commit.node_pos);

                        // Subtle connector stem from graph dot to card
                        let stem_end = match scene.orientation {
                            CanvasOrientation::Horizontal => {
                                to_screen((commit.node_pos.0, commit.card_rect.y))
                            }
                            CanvasOrientation::Vertical => {
                                to_screen((commit.card_rect.x, commit.node_pos.1))
                            }
                        };
                        let mut stem = PathBuilder::stroke(px((1.2 * camera.zoom).clamp(0.8, 1.8)));
                        stem.move_to(center);
                        stem.line_to(stem_end);
                        if let Ok(path) = stem.build() {
                            window.paint_path(path, with_alpha(base_color, 0.32 * alpha));
                        }

                        // HEAD ambient aura + outer ring
                        if commit.is_head {
                            let aura_r = dot_r * 3.0;
                            window.paint_quad(quad(
                                Bounds::new(
                                    point(center.x - px(aura_r), center.y - px(aura_r)),
                                    size(px(aura_r * 2.0), px(aura_r * 2.0)),
                                ),
                                px(aura_r),
                                with_alpha(palette.primary, 0.14 * alpha),
                                px(0.0),
                                transparent_black(),
                                BorderStyle::Solid,
                            ));
                            let ring_r = dot_r * 1.85;
                            window.paint_quad(quad(
                                Bounds::new(
                                    point(center.x - px(ring_r), center.y - px(ring_r)),
                                    size(px(ring_r * 2.0), px(ring_r * 2.0)),
                                ),
                                px(ring_r),
                                transparent_black(),
                                px((1.8 * camera.zoom).clamp(1.2, 2.5)),
                                with_alpha(palette.primary, 0.92 * alpha),
                                BorderStyle::Solid,
                            ));
                        }

                        // Commit crystallization ripple ring when HEAD advances!
                        if let Some(p) = crystallize {
                            let eased = 1.0 - (1.0 - p).powi(3);
                            let ripple_r = (dot_r + 36.0 * eased * camera.zoom).max(dot_r);
                            let ripple_alpha = (1.0 - p).powf(1.3).clamp(0.0, 1.0) * 0.85;
                            window.paint_quad(quad(
                                Bounds::new(
                                    point(center.x - px(ripple_r), center.y - px(ripple_r)),
                                    size(px(ripple_r * 2.0), px(ripple_r * 2.0)),
                                ),
                                px(ripple_r),
                                with_alpha(palette.primary, ripple_alpha * 0.12),
                                px((2.4 * camera.zoom).clamp(1.2, 3.2)),
                                with_alpha(palette.primary, ripple_alpha),
                                BorderStyle::Solid,
                            ));
                        }

                        // Knockout halo so branch edges terminate crisply at the dot
                        let halo_r = dot_r + 2.0;
                        window.paint_quad(quad(
                            Bounds::new(
                                point(center.x - px(halo_r), center.y - px(halo_r)),
                                size(px(halo_r * 2.0), px(halo_r * 2.0)),
                            ),
                            px(halo_r),
                            palette.background,
                            px(0.0),
                            transparent_black(),
                            BorderStyle::Solid,
                        ));

                        // Commit dot (solid) or merge ring (hollow)
                        if commit.is_merge {
                            window.paint_quad(quad(
                                Bounds::new(
                                    point(center.x - px(dot_r), center.y - px(dot_r)),
                                    size(px(dot_r * 2.0), px(dot_r * 2.0)),
                                ),
                                px(dot_r),
                                palette.background,
                                px((2.2 * camera.zoom).clamp(1.5, 3.0)),
                                dot_color,
                                BorderStyle::Solid,
                            ));
                        } else {
                            window.paint_quad(quad(
                                Bounds::new(
                                    point(center.x - px(dot_r), center.y - px(dot_r)),
                                    size(px(dot_r * 2.0), px(dot_r * 2.0)),
                                ),
                                px(dot_r),
                                dot_color,
                                px(0.0),
                                transparent_black(),
                                BorderStyle::Solid,
                            ));
                        }
                    }
                });
            },
        )
        .size_full()
        .into_any_element()
    }

    // -----------------------------------------------------------------------
    // World-Space Interactive Cards (Commit Cards, Working Hub, Satellites)
    // -----------------------------------------------------------------------

    fn render_world_cards(&self, now: Instant, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let (vw, vh) = self.viewport_size();
        let viewport = if vw > 1.0 && vh > 1.0 {
            self.camera.visible_world_rect((vw, vh)).expanded(160.0)
        } else {
            CanvasRect::new(-2000.0, -1000.0, 4000.0, 2000.0)
        };
        let tier = self.camera.zoom_tier();

        let mut elements: Vec<AnyElement> = Vec::new();

        // Viewport-culled Commit Cards
        for commit in self.scene.visible_commits(viewport) {
            elements.push(self.render_commit_card(commit, tier, cx));
        }

        let hub_sr = hub_screen_rect(&self.scene, &self.camera, self.orientation);
        let head_commit_sr = self
            .scene
            .commits
            .iter()
            .find(|c| c.is_head)
            .or_else(|| self.scene.commits.first())
            .map(|c| {
                commit_screen_rect(
                    c,
                    &self.camera,
                    self.orientation,
                    self.filter.show_commit_details,
                )
            });

        // Live Working Changes Hub
        if self
            .scene
            .working_hub
            .hub_rect
            .expanded(120.0)
            .intersects(&viewport)
        {
            elements.push(self.render_working_hub_card(hub_sr, now, cx));
        }

        // Animated File Satellites + Floating Delta Pills (auto-fold to a clean
        // summary pill below 50% zoom so stacked satellites never overlap)
        if !self.scene.working_hub.satellites.is_empty()
            && self.camera.zoom < SATELLITE_FOLD_ZOOM_THRESHOLD
        {
            let summary_sr = folded_satellites_summary_screen_rect(hub_sr);
            elements.push(self.render_folded_satellites_pill(
                summary_sr,
                self.scene.working_hub.total_files,
                cx,
            ));
        } else {
            for sat in &self.scene.working_hub.satellites {
                if !sat.rect.expanded(80.0).intersects(&viewport) {
                    continue;
                }
                let sat_has_offset = self.manual_offsets.satellites.contains_key(&sat.path);
                let sat_sr = satellite_screen_rect(sat, hub_sr, &self.camera, sat_has_offset);
                elements.push(self.render_satellite_card(sat, sat_sr, now, cx));
                for floater in self.animator.floating_deltas_for(&sat.path, now) {
                    elements.push(self.render_floating_delta(sat, floater, now, cx));
                }
            }
        }

        // Scrollable Changed Files card (automatically used when 6+ files are modified)
        if let Some(rect) = self.scene.working_hub.file_list_rect
            && rect.expanded(80.0).intersects(&viewport)
        {
            let has_fl_offset = self.manual_offsets.file_list.0.abs() >= 0.01
                || self.manual_offsets.file_list.1.abs() >= 0.01;
            let list_sr = file_list_screen_rect(
                rect,
                hub_sr,
                head_commit_sr,
                &self.camera,
                self.orientation,
                has_fl_offset,
            );
            elements.push(self.render_working_file_list_card(list_sr, now, cx));
        }

        // Overflow pill (+N more files)
        if self.scene.working_hub.overflow_count > 0
            && self.camera.zoom >= SATELLITE_FOLD_ZOOM_THRESHOLD
            && let Some(rect) = self.scene.working_hub.overflow_rect
            && rect.expanded(80.0).intersects(&viewport)
        {
            elements.push(self.render_overflow_card(
                rect,
                self.scene.working_hub.overflow_count,
                cx,
            ));
        }

        // Linked Active Git Worktrees (live mini-hubs)
        for wt in &self.scene.worktree_badges {
            if !wt.rect.expanded(80.0).intersects(&viewport) {
                continue;
            }
            let wt_has_offset = self.manual_offsets.worktrees.contains_key(&wt.path);
            let wt_sr = worktree_screen_rect(wt, &self.camera, self.orientation, wt_has_offset);
            elements.push(self.render_worktree_badge_card(wt, wt_sr, cx));
        }

        elements
    }

    fn render_folded_satellites_pill(
        &self,
        sr: CanvasRect,
        total_files: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = *cx.palette();
        let label = if total_files == 1 {
            "1 changed file".to_string()
        } else {
            format!("{total_files} changed files")
        };
        div()
            .id("canvas-sat-folded-summary")
            .absolute()
            .left(px(sr.x))
            .top(px(sr.y))
            .w(px(sr.width))
            .h(px(sr.height))
            .px(px(10.0))
            .rounded(Radius::Lg.px(cx))
            .bg(palette.card)
            .border_1()
            .border_color(palette.border_base)
            .shadow(vec![
                BoxShadow::new(px(0.0), px(2.0), palette.shadow_raised.into()).blur_radius(px(6.0)),
            ])
            .cursor_pointer()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(6.0))
            .tooltip(mergeon_ui::tooltip(
                "Zoom in to see individual file cards, or click to inspect all changed files",
            ))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(|this, _, _, cx| {
                cx.stop_propagation();
                this.open_working_files_inspector(cx);
            }))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(5.0))
                    .min_w_0()
                    .child(
                        mergeon_ui::icon(Lucide::FileDiff)
                            .size(px(12.0))
                            .tone(IconTone::Active),
                    )
                    .child(
                        div()
                            .truncate()
                            .text_size(text::CAPTION)
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(palette.text_1)
                            .child(label),
                    ),
            )
            .child(
                mergeon_ui::icon(Lucide::ChevronRight)
                    .size(px(11.0))
                    .tone(IconTone::Muted),
            )
            .into_any_element()
    }

    fn render_working_file_list_card(
        &self,
        sr: CanvasRect,
        now: Instant,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = *cx.palette();
        let files = &self.snapshot.working_tree.files;
        let is_being_dragged =
            matches!(self.drag_target, Some(CanvasDragTarget::FileList)) && self.drag_moved;

        // When zoomed far out (< 56%), fold into a sleek draggable summary pill
        // so the tall list card never crowds commits or `HEAD`.
        if self.camera.zoom < FILE_LIST_FOLD_ZOOM_THRESHOLD {
            return div()
                .id("canvas-working-file-list")
                .absolute()
                .left(px(sr.x))
                .top(px(sr.y))
                .w(px(sr.width))
                .h(px(sr.height))
                .px(px(10.0))
                .rounded(Radius::Lg.px(cx))
                .bg(palette.card)
                .border_1()
                .border_color(if is_being_dragged {
                    Hsla::from(palette.primary)
                } else {
                    palette.border_base.into()
                })
                .shadow(vec![
                    BoxShadow::new(px(0.0), px(2.0), palette.shadow_raised.into())
                        .blur_radius(px(8.0)),
                ])
                .when(is_being_dragged, |el| el.cursor_grabbing())
                .when(!is_being_dragged, |el| el.cursor_grab())
                .flex()
                .items_center()
                .justify_between()
                .gap(px(6.0))
                .tooltip(mergeon_ui::tooltip(
                    "Drag to move · Zoom in for scrollable list · Click to inspect",
                ))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, event: &MouseDownEvent, window, cx| {
                        cx.stop_propagation();
                        this.start_drag(CanvasDragTarget::FileList, event.position, window, cx);
                    }),
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
                    if this.take_suppressed_click() {
                        return;
                    }
                    this.open_working_files_inspector(cx);
                }))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(5.0))
                        .min_w_0()
                        .child(
                            mergeon_ui::icon(Lucide::FileDiff)
                                .size(px(12.0))
                                .tone(IconTone::Active),
                        )
                        .child(
                            div()
                                .truncate()
                                .text_size(text::CAPTION)
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(palette.text_1)
                                .child(format!("Changed Files ({})", files.len())),
                        ),
                )
                .child(
                    mergeon_ui::icon(Lucide::ChevronRight)
                        .size(px(11.0))
                        .tone(IconTone::Muted),
                )
                .into_any_element();
        }

        let rows: Vec<AnyElement> = files
            .iter()
            .map(|entry| {
                let entry_clone = entry.clone();
                let (dir_raw, basename) = split_path(&entry.path);
                let compact_dir = compact_dir_prefix(&dir_raw, 28);
                let glow = self.animator.file_glow(&entry.path, now);
                let is_open = self.diff_drawer.as_ref().is_some_and(|d| {
                    matches!(
                        &d.target,
                        ObserveDiffTarget::WorkingTree { path, worktree: None, .. }
                        if path == &entry.path
                    )
                });
                let row_bg: Hsla = if is_open {
                    palette.primary_soft.into()
                } else if let Some((kind, intensity)) = glow {
                    with_alpha(delta_kind_color(kind, &palette), 0.14 * intensity)
                } else {
                    transparent_black()
                };

                div()
                    .id(SharedString::from(format!("canvas-fl-row-{}", entry.path)))
                    .px(px(8.0))
                    .py(px(5.0))
                    .rounded(Radius::Md.px(cx))
                    .bg(row_bg)
                    .hover(|s| s.bg(palette.bg_hover))
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .tooltip(mergeon_ui::tooltip(entry.path.clone()))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        let staged = entry_clone.staged && !entry_clone.unstaged;
                        this.open_working_file_diff(&entry_clone, staged, cx);
                    }))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .min_w_0()
                            .child(mergeon_ui::status_badge(&entry.status))
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .min_w_0()
                                    .child(
                                        div()
                                            .truncate()
                                            .text_size(text::CAPTION)
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(palette.text_1)
                                            .child(basename),
                                    )
                                    .when(!compact_dir.is_empty(), |el| {
                                        el.child(
                                            div()
                                                .truncate()
                                                .text_size(text::MICRO)
                                                .text_color(palette.text_3)
                                                .child(compact_dir),
                                        )
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_shrink_0()
                            .items_center()
                            .gap(px(4.0))
                            .text_size(text::MICRO)
                            .font_weight(FontWeight::SEMIBOLD)
                            .when(entry.additions > 0, |el| {
                                el.child(
                                    div()
                                        .text_color(palette.diff_add_sign)
                                        .child(format!("+{}", entry.additions)),
                                )
                            })
                            .when(entry.deletions > 0, |el| {
                                el.child(
                                    div()
                                        .text_color(palette.diff_del_sign)
                                        .child(format!("-{}", entry.deletions)),
                                )
                            }),
                    )
                    .into_any_element()
            })
            .collect();

        div()
            .id("canvas-working-file-list")
            .absolute()
            .left(px(sr.x))
            .top(px(sr.y))
            .w(px(sr.width))
            .h(px(sr.height))
            .rounded(Radius::Xl.px(cx))
            .bg(palette.card)
            .border_1()
            .border_color(if is_being_dragged {
                Hsla::from(palette.primary)
            } else {
                palette.border_base.into()
            })
            .shadow(vec![
                BoxShadow::new(px(0.0), px(4.0), palette.shadow_raised.into())
                    .blur_radius(px(14.0)),
            ])
            .overflow_hidden()
            .flex()
            .flex_col()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_scroll_wheel(|_, _, cx| cx.stop_propagation())
            // Draggable Header
            .child(
                div()
                    .id("canvas-working-file-list-header")
                    .flex_none()
                    .px(px(10.0))
                    .py(px(7.0))
                    .border_b_1()
                    .border_color(palette.border_hair)
                    .bg(palette.bg_inset)
                    .when(is_being_dragged, |el| el.cursor_grabbing())
                    .when(!is_being_dragged, |el| el.cursor_grab())
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(6.0))
                    .tooltip(mergeon_ui::tooltip("Drag header to move · Press R to Tidy"))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, event: &MouseDownEvent, window, cx| {
                            cx.stop_propagation();
                            this.start_drag(CanvasDragTarget::FileList, event.position, window, cx);
                        }),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(5.0))
                            .child(
                                mergeon_ui::icon(Lucide::FileDiff)
                                    .size(px(12.0))
                                    .tone(IconTone::Active),
                            )
                            .child(
                                div()
                                    .text_size(text::CAPTION)
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(palette.text_1)
                                    .child(format!("Changed Files ({})", files.len())),
                            ),
                    )
                    .child(
                        div()
                            .text_size(text::MICRO)
                            .text_color(palette.text_3)
                            .child("Drag · Scroll"),
                    ),
            )
            // Scrollable file list body
            .child(
                div()
                    .id("canvas-working-file-list-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .p(px(5.0))
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .children(rows),
            )
            .into_any_element()
    }

    /// Las sesiones de agentes de los terminales (la vista del repositorio
    /// las pasa cuando cambian).
    pub fn set_agent_marks(
        &mut self,
        marks: Vec<mergeon_agent::AgentMark>,
        cx: &mut Context<Self>,
    ) {
        if self.agent_marks != marks {
            self.agent_marks = marks;
            cx.notify();
        }
    }

    /// Los agentes que manda un host remoto. Allí no hay pestaña que mirar:
    /// un turno terminado se muestra hasta que el agente cambie de estado.
    fn set_remote_agents(&mut self, agents: &[mergeon_agent::AgentRecord], cx: &mut Context<Self>) {
        let marks = agents
            .iter()
            .filter_map(|record| mergeon_agent::AgentMark::new(record, true))
            .collect();
        self.set_agent_marks(marks, cx);
    }

    /// La sesión más urgente del worktree: las que corren dentro de su
    /// carpeta y no dentro de otro worktree anidado en ella.
    fn agent_mark_for_worktree(&self, path: &str) -> Option<&mergeon_agent::AgentMark> {
        let badges = &self.scene.worktree_badges;
        self.agent_marks
            .iter()
            .filter(|mark| {
                let cwd = std::path::Path::new(&mark.cwd);
                cwd.starts_with(path)
                    && !badges
                        .iter()
                        .any(|other| other.path.len() > path.len() && cwd.starts_with(&other.path))
            })
            .max_by_key(|mark| mark.state.urgency())
    }

    fn render_worktree_badge_card(
        &self,
        wt: &WorktreeBadgeNode,
        sr: CanvasRect,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = *cx.palette();
        let agent = self.agent_mark_for_worktree(&wt.path).map(|mark| {
            let color: Hsla = match mark.state {
                mergeon_agent::AgentState::NeedsInput => palette.warning.into(),
                mergeon_agent::AgentState::Finished => palette.success.into(),
                mergeon_agent::AgentState::Error => palette.destructive.into(),
                _ => palette.info.into(),
            };
            (color, mark.text.clone())
        });
        let agent_line = agent
            .as_ref()
            .map(|(_, text)| format!("\n{text}"))
            .unwrap_or_default();
        let agent_icon = |size: f32| {
            agent.as_ref().map(|(color, _)| {
                mergeon_ui::icon(Lucide::Bot)
                    .size(px(size))
                    .text_color(*color)
                    .flex_shrink_0()
            })
        };
        let is_clean = wt.is_clean();
        let accent: Hsla = if is_clean {
            palette.info.into()
        } else {
            palette.warning.into()
        };
        let wt_path_drag = wt.path.clone();
        let wt_path_click = wt.path.clone();
        let is_selected = self.selected_worktree.as_deref() == Some(wt.path.as_str());
        let is_being_dragged = matches!(
            &self.drag_target,
            Some(CanvasDragTarget::Worktree(p)) if p == &wt.path && self.drag_moved
        );
        let branch_label = wt.branch.clone().unwrap_or_else(|| "detached".to_string());
        let (primary_title, secondary_label) =
            worktree_display_labels(&wt.name, wt.branch.as_deref());

        if self.camera.zoom < WORKTREE_COMPACT_ZOOM_THRESHOLD {
            return div()
                .id(SharedString::from(format!("canvas-wt-ov-{}", wt.path)))
                .absolute()
                .left(px(sr.x))
                .top(px(sr.y))
                .w(px(sr.width))
                .h(px(sr.height))
                .px(px(8.0))
                .rounded(Radius::Md.px(cx))
                .bg(if is_selected {
                    palette.card
                } else {
                    palette.bg_raised
                })
                .border_1()
                .border_color(if is_being_dragged || is_selected {
                    Hsla::from(palette.primary)
                } else {
                    with_alpha(accent, 0.55)
                })
                .when(is_being_dragged, |el| el.cursor_grabbing())
                .when(!is_being_dragged, |el| el.cursor_grab())
                .flex()
                .items_center()
                .justify_between()
                .gap(px(5.0))
                .tooltip(mergeon_ui::tooltip(format!(
                    "Worktree: {}\nBranch: {}{agent_line}\nClick to inspect changes & branch diff",
                    wt.path, branch_label
                )))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                        cx.stop_propagation();
                        this.start_drag(
                            CanvasDragTarget::Worktree(wt_path_drag.clone()),
                            event.position,
                            window,
                            cx,
                        );
                    }),
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    if this.take_suppressed_click() {
                        return;
                    }
                    this.select_worktree_with_tab(
                        Some(wt_path_click.clone()),
                        Some(ChangesInspectorTab::BranchNet),
                        cx,
                    );
                }))
                .child(
                    div()
                        .size(px(6.0))
                        .flex_shrink_0()
                        .rounded_full()
                        .bg(if is_selected {
                            Hsla::from(palette.primary)
                        } else {
                            accent
                        }),
                )
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_size(text::MICRO)
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(palette.text_1)
                        .child(primary_title),
                )
                .children(agent_icon(10.0))
                .child(
                    div()
                        .flex_shrink_0()
                        .text_size(text::MICRO)
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(accent)
                        .child(if is_clean {
                            "clean".to_string()
                        } else {
                            format!("{}f", wt.dirty_files)
                        }),
                )
                .into_any_element();
        }

        div()
            .id(SharedString::from(format!("canvas-wt-{}", wt.path)))
            .absolute()
            .left(px(sr.x))
            .top(px(sr.y))
            .w(px(sr.width))
            .h(px(sr.height))
            .px(px(10.0))
            .py(px(6.0))
            .rounded(Radius::Lg.px(cx))
            .bg(if is_selected {
                palette.card
            } else {
                palette.bg_raised
            })
            .border_1()
            .border_color(if is_being_dragged || is_selected {
                Hsla::from(palette.primary)
            } else {
                with_alpha(accent, 0.55)
            })
            .shadow(vec![
                BoxShadow::new(
                    px(0.0),
                    px(2.0),
                    with_alpha(
                        if is_selected {
                            Hsla::from(palette.primary)
                        } else {
                            accent
                        },
                        if is_selected { 0.28 } else { 0.14 },
                    ),
                )
                .blur_radius(px(if is_selected { 14.0 } else { 10.0 })),
            ])
            .overflow_hidden()
            .when(is_being_dragged, |el| el.cursor_grabbing())
            .when(!is_being_dragged, |el| el.cursor_grab())
            .flex()
            .flex_col()
            .justify_between()
            .gap(px(3.0))
            .tooltip(mergeon_ui::tooltip(format!(
                "Worktree: {}\nBranch: {}{agent_line}\nClick to inspect changes & branch diff",
                wt.path, branch_label
            )))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    this.start_drag(
                        CanvasDragTarget::Worktree(wt_path_drag.clone()),
                        event.position,
                        window,
                        cx,
                    );
                }),
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                if this.take_suppressed_click() {
                    return;
                }
                this.select_worktree_with_tab(
                    Some(wt_path_click.clone()),
                    Some(ChangesInspectorTab::BranchNet),
                    cx,
                );
            }))
            // Top row: folder icon + worktree name + dirty pill
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(6.0))
                    .min_w_0()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(5.0))
                            .min_w_0()
                            .child(
                                mergeon_ui::icon(Lucide::FolderTree)
                                    .size(px(12.0))
                                    .tone(IconTone::Muted),
                            )
                            .child(
                                div()
                                    .truncate()
                                    .text_size(text::CAPTION)
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(palette.text_1)
                                    .child(primary_title),
                            )
                            .children(agent_icon(12.0)),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .px(px(5.0))
                            .py(px(1.0))
                            .rounded(Radius::Sm.px(cx))
                            .bg(if is_clean {
                                palette.info_soft
                            } else {
                                palette.warning_soft
                            })
                            .text_size(text::MICRO)
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(if is_clean {
                                palette.info_foreground
                            } else {
                                palette.warning_soft_foreground
                            })
                            .child(if is_clean {
                                "Clean".to_string()
                            } else {
                                format!("{}f", wt.dirty_files)
                            }),
                    ),
            )
            // Bottom row: branch name + +A -D stats
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(6.0))
                    .min_w_0()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(3.0))
                            .min_w_0()
                            .text_size(text::MICRO)
                            .text_color(palette.text_3)
                            .child(
                                mergeon_ui::icon(Lucide::GitBranch)
                                    .size(px(10.0))
                                    .tone(IconTone::Muted),
                            )
                            .child(div().truncate().child(secondary_label)),
                    )
                    .when(!is_clean && (wt.additions > 0 || wt.deletions > 0), |el| {
                        el.child(
                            div()
                                .flex()
                                .flex_shrink_0()
                                .items_center()
                                .gap(px(4.0))
                                .text_size(text::MICRO)
                                .font_weight(FontWeight::SEMIBOLD)
                                .when(wt.additions > 0, |s| {
                                    s.child(
                                        div()
                                            .text_color(palette.diff_add_sign)
                                            .child(format!("+{}", wt.additions)),
                                    )
                                })
                                .when(wt.deletions > 0, |s| {
                                    s.child(
                                        div()
                                            .text_color(palette.diff_del_sign)
                                            .child(format!("-{}", wt.deletions)),
                                    )
                                }),
                        )
                    }),
            )
            .into_any_element()
    }

    fn render_commit_card(
        &self,
        commit: &CommitCardNode,
        tier: ZoomTier,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = *cx.palette();
        let mono = code_font_family(cx);
        let accent = if commit.is_head {
            Hsla::from(palette.primary)
        } else {
            resolve_color(&commit.color_spec, cx)
        };
        let dimmed = self.is_commit_dimmed(&commit.full_hash);
        let selected = matches!(
            &self.inspector,
            Some(InspectorPanel::Commit(hash)) if hash == &commit.full_hash
        );

        let full_hash_drag = commit.full_hash.clone();
        let full_hash_click = commit.full_hash.clone();
        let is_being_dragged = matches!(
            &self.drag_target,
            Some(CanvasDragTarget::Commit(hash)) if hash == &commit.full_hash && self.drag_moved
        );
        let (sx, _sy) = self
            .camera
            .world_to_screen((commit.card_rect.x, commit.card_rect.y));
        let card_w = (commit.card_rect.width * self.camera.zoom).max(120.0);

        match tier {
            ZoomTier::Overview => {
                // Compact glowing title + branch pills anchored near node_pos,
                // dynamically capped to the scaled lane/column pitch so pills
                // never overlap neighboring commits or spines even at MIN_ZOOM.
                let (nx, ny) = self.camera.world_to_screen(commit.node_pos);
                let pill_max_w = match self.orientation {
                    CanvasOrientation::Horizontal => {
                        (crate::layout::H_STEP_X * self.camera.zoom - 16.0).clamp(68.0, 148.0)
                    }
                    CanvasOrientation::Vertical => {
                        (crate::layout::V_LANE_STEP_X * self.camera.zoom - 26.0).clamp(68.0, 148.0)
                    }
                };
                let pill_x = match self.orientation {
                    CanvasOrientation::Horizontal => nx - pill_max_w * 0.5,
                    CanvasOrientation::Vertical => nx + 14.0,
                };
                let pill_y = match self.orientation {
                    CanvasOrientation::Horizontal => ny + 10.0,
                    CanvasOrientation::Vertical => ny - 13.0,
                };
                let primary_badge = commit.refs.first().cloned();
                div()
                    .id(SharedString::from(format!(
                        "canvas-commit-ov-{}",
                        commit.full_hash
                    )))
                    .absolute()
                    .left(px(pill_x))
                    .top(px(pill_y))
                    .max_w(px(pill_max_w))
                    .px(px(7.0))
                    .py(px(3.0))
                    .rounded(Radius::Md.px(cx))
                    .bg(if selected {
                        palette.primary_soft.into()
                    } else {
                        with_alpha(palette.card, 0.94)
                    })
                    .border_1()
                    .border_color(if selected || commit.is_head || is_being_dragged {
                        accent
                    } else {
                        palette.border_base.into()
                    })
                    .when(dimmed, |el| el.opacity(0.24))
                    .when(is_being_dragged, |el| el.cursor_grabbing())
                    .when(!is_being_dragged, |el| el.cursor_grab())
                    .flex()
                    .items_center()
                    .gap(px(4.0))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                            cx.stop_propagation();
                            this.start_drag(
                                CanvasDragTarget::Commit(full_hash_drag.clone()),
                                event.position,
                                window,
                                cx,
                            );
                        }),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        if this.take_suppressed_click() {
                            return;
                        }
                        this.select_commit(full_hash_click.clone(), cx);
                    }))
                    .child(
                        div()
                            .size(px(6.0))
                            .flex_shrink_0()
                            .rounded_full()
                            .bg(accent),
                    )
                    .when_some(primary_badge, |el, badge| {
                        el.child(
                            div()
                                .flex_shrink_0()
                                .text_size(px(9.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(if badge.is_head {
                                    palette.primary_text
                                } else {
                                    palette.text_2
                                })
                                .child(badge.label),
                        )
                    })
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_size(text::MICRO)
                            .text_color(palette.text_1)
                            .child(commit.title.clone()),
                    )
                    .into_any_element()
            }
            ZoomTier::Standard | ZoomTier::Detail => {
                let is_detail = tier == ZoomTier::Detail;
                let show_details = self.filter.show_commit_details;
                let border_color = if selected {
                    Hsla::from(palette.primary)
                } else if commit.is_head {
                    with_alpha(palette.primary, 0.65)
                } else {
                    palette.border_base.into()
                };
                let bg_color: Hsla = if selected {
                    palette.bg_raised.into()
                } else {
                    palette.card.into()
                };

                if !show_details {
                    let badges: Vec<AnyElement> = commit
                        .refs
                        .iter()
                        .take(2)
                        .map(|b| self.render_branch_pill(b, &commit.full_hash, cx))
                        .collect();
                    let extra_refs = commit.refs.len().saturating_sub(2);
                    let has_badges = !badges.is_empty();
                    let compact_h = (commit.card_rect.height * self.camera.zoom).max(38.0);
                    let (_, cy) = self.camera.world_to_screen(commit.card_rect.center());
                    let top_y = cy - compact_h * 0.5;
                    let tooltip_text = format!(
                        "{}\n{} · {} · {}",
                        commit.title, commit.hash, commit.author, commit.relative_date
                    );

                    return div()
                        .id(SharedString::from(format!(
                            "canvas-commit-{}",
                            commit.full_hash
                        )))
                        .absolute()
                        .left(px(sx))
                        .top(px(top_y))
                        .w(px(card_w))
                        .h(px(compact_h))
                        .rounded(Radius::Lg.px(cx))
                        .bg(bg_color)
                        .border_1()
                        .border_color(border_color)
                        .when(selected || commit.is_head, |el| {
                            el.shadow(vec![
                                BoxShadow::new(
                                    px(0.0),
                                    px(3.0),
                                    with_alpha(accent, if selected { 0.24 } else { 0.12 }),
                                )
                                .blur_radius(px(12.0)),
                            ])
                        })
                        .when(!selected && !commit.is_head, |el| {
                            el.shadow(vec![
                                BoxShadow::new(px(0.0), px(1.5), palette.shadow_raised.into())
                                    .blur_radius(px(5.0)),
                            ])
                        })
                        .when(dimmed, |el| el.opacity(0.26))
                        .overflow_hidden()
                        .tooltip(mergeon_ui::tooltip(tooltip_text))
                        .when(is_being_dragged, |el| el.cursor_grabbing())
                        .when(!is_being_dragged, |el| el.cursor_grab())
                        .flex()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                                cx.stop_propagation();
                                this.start_drag(
                                    CanvasDragTarget::Commit(full_hash_drag.clone()),
                                    event.position,
                                    window,
                                    cx,
                                );
                            }),
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            if this.take_suppressed_click() {
                                return;
                            }
                            this.select_commit(full_hash_click.clone(), cx);
                        }))
                        .child(div().w(px(3.5)).flex_shrink_0().bg(accent))
                        .child(if has_badges {
                            div()
                                .flex()
                                .flex_col()
                                .justify_center()
                                .flex_1()
                                .min_w_0()
                                .px(px(9.0))
                                .py(px(4.0))
                                .gap(px(3.0))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .gap(px(5.0))
                                        .min_w_0()
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .gap(px(4.0))
                                                .min_w_0()
                                                .overflow_hidden()
                                                .children(badges)
                                                .when(extra_refs > 0, |el| {
                                                    el.child(
                                                        div()
                                                            .flex_shrink_0()
                                                            .text_size(text::MICRO)
                                                            .text_color(palette.text_3)
                                                            .child(format!("+{extra_refs}")),
                                                    )
                                                }),
                                        )
                                        .child(
                                            div()
                                                .flex_shrink_0()
                                                .font_family(mono.clone())
                                                .text_size(text::MICRO)
                                                .text_color(if commit.is_head {
                                                    palette.primary_text
                                                } else {
                                                    palette.text_3
                                                })
                                                .child(commit.hash.clone()),
                                        ),
                                )
                                .child(
                                    div()
                                        .min_w_0()
                                        .truncate()
                                        .text_size(text::UI)
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(palette.text_1)
                                        .child(commit.title.clone()),
                                )
                        } else {
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .flex_1()
                                .min_w_0()
                                .px(px(10.0))
                                .gap(px(8.0))
                                .child(
                                    div()
                                        .min_w_0()
                                        .truncate()
                                        .text_size(text::UI)
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(palette.text_1)
                                        .child(commit.title.clone()),
                                )
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .font_family(mono.clone())
                                        .text_size(text::MICRO)
                                        .text_color(palette.text_3)
                                        .child(commit.hash.clone()),
                                )
                        })
                        .into_any_element();
                }

                let badges: Vec<AnyElement> = commit
                    .refs
                    .iter()
                    .take(3)
                    .map(|b| self.render_branch_pill(b, &commit.full_hash, cx))
                    .collect();
                let extra_refs = commit.refs.len().saturating_sub(3);

                let body_text = if is_detail && !commit.description.is_empty() {
                    let lines: Vec<&str> = commit.description.lines().take(6).collect();
                    let mut text = lines.join("\n");
                    if commit.description.lines().count() > 6 {
                        text.push('…');
                    }
                    text
                } else {
                    commit.description_preview.clone()
                };

                let detail_sr = commit_screen_rect(commit, &self.camera, self.orientation, true);
                div()
                    .id(SharedString::from(format!(
                        "canvas-commit-{}",
                        commit.full_hash
                    )))
                    .absolute()
                    .left(px(detail_sr.x))
                    .top(px(detail_sr.y))
                    .w(px(detail_sr.width))
                    .h(px(detail_sr.height))
                    .rounded(Radius::Xl.px(cx))
                    .bg(bg_color)
                    .border_1()
                    .border_color(border_color)
                    .when(selected || commit.is_head, |el| {
                        el.shadow(vec![
                            BoxShadow::new(
                                px(0.0),
                                px(4.0),
                                with_alpha(accent, if selected { 0.24 } else { 0.12 }),
                            )
                            .blur_radius(px(14.0)),
                        ])
                    })
                    .when(!selected && !commit.is_head, |el| {
                        el.shadow(vec![
                            BoxShadow::new(px(0.0), px(2.0), palette.shadow_raised.into())
                                .blur_radius(px(6.0)),
                        ])
                    })
                    .when(dimmed, |el| el.opacity(0.26))
                    .overflow_hidden()
                    .when(is_being_dragged, |el| el.cursor_grabbing())
                    .when(!is_being_dragged, |el| el.cursor_grab())
                    .flex()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                            cx.stop_propagation();
                            this.start_drag(
                                CanvasDragTarget::Commit(full_hash_drag.clone()),
                                event.position,
                                window,
                                cx,
                            );
                        }),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        if this.take_suppressed_click() {
                            return;
                        }
                        this.select_commit(full_hash_click.clone(), cx);
                    }))
                    // Colored left accent spine
                    .child(div().w(px(3.5)).flex_shrink_0().bg(accent))
                    // Card content
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .px(px(10.0))
                            .py(px(8.0))
                            .gap(px(4.0))
                            // Top metadata row: refs + short SHA
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(6.0))
                                    .min_w_0()
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .flex_wrap()
                                            .gap(px(4.0))
                                            .min_w_0()
                                            .children(badges)
                                            .when(extra_refs > 0, |el| {
                                                el.child(
                                                    div()
                                                        .text_size(text::MICRO)
                                                        .text_color(palette.text_3)
                                                        .child(format!("+{extra_refs}")),
                                                )
                                            }),
                                    )
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .font_family(mono.clone())
                                            .text_size(text::MICRO)
                                            .text_color(if commit.is_head {
                                                palette.primary_text
                                            } else {
                                                palette.text_3
                                            })
                                            .child(commit.hash.clone()),
                                    ),
                            )
                            // Commit Subject (Title)
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(if is_detail { text::BODY } else { text::UI })
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(palette.text_1)
                                    .child(commit.title.clone()),
                            )
                            // Commit Description Preview / Detail body
                            .when(!body_text.is_empty(), |el| {
                                el.child(
                                    div()
                                        .min_w_0()
                                        .overflow_hidden()
                                        .text_size(text::CAPTION)
                                        .line_height(relative(1.35))
                                        .text_color(palette.text_2)
                                        .child(body_text),
                                )
                            })
                            // Footer: Author + Relative Date
                            .child(
                                div()
                                    .mt_auto()
                                    .pt(px(2.0))
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(8.0))
                                    .text_size(text::MICRO)
                                    .text_color(palette.text_3)
                                    .child(div().min_w_0().truncate().child(commit.author.clone()))
                                    .child(
                                        div().flex_shrink_0().child(commit.relative_date.clone()),
                                    ),
                            ),
                    )
                    .into_any_element()
            }
        }
    }

    fn render_branch_pill(
        &self,
        badge: &BranchBadge,
        tip_hash: &str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = *cx.palette();
        let active_filter = self
            .highlighted_branch
            .as_ref()
            .is_some_and(|h| h.label == badge.label && h.tip_hash == tip_hash);
        let (bg, fg, border): (Hsla, Hsla, Hsla) =
            if badge.is_head || badge.kind == BranchBadgeKind::Head {
                (
                    palette.primary_soft.into(),
                    palette.primary_soft_foreground.into(),
                    palette.primary_soft_border.into(),
                )
            } else {
                match badge.kind {
                    BranchBadgeKind::Tag => (
                        palette.warning_soft.into(),
                        palette.warning_soft_foreground.into(),
                        with_alpha(palette.warning, 0.45),
                    ),
                    BranchBadgeKind::RemoteBranch => (
                        palette.info_soft.into(),
                        palette.info_foreground.into(),
                        with_alpha(palette.info, 0.35),
                    ),
                    BranchBadgeKind::LocalBranch | BranchBadgeKind::Head => {
                        let c = resolve_color(&badge.color_spec, cx);
                        (
                            with_alpha(c, 0.14),
                            palette.text_1.into(),
                            with_alpha(c, 0.42),
                        )
                    }
                }
            };

        let icon = match badge.kind {
            BranchBadgeKind::Tag => Lucide::Tag,
            BranchBadgeKind::RemoteBranch => Lucide::Cloud,
            BranchBadgeKind::Head | BranchBadgeKind::LocalBranch => Lucide::GitBranch,
        };

        let label_click = badge.label.clone();
        let hash_click = tip_hash.to_string();
        let label_hover = badge.label.clone();
        let hash_hover = tip_hash.to_string();

        div()
            .id(SharedString::from(format!(
                "canvas-ref-{}-{}",
                tip_hash, badge.full_name
            )))
            .flex()
            .items_center()
            .gap(px(3.0))
            .px(px(5.0))
            .py(px(1.5))
            .rounded(Radius::Sm.px(cx))
            .bg(if active_filter {
                palette.primary.into()
            } else {
                bg
            })
            .border_1()
            .border_color(if active_filter {
                palette.primary.into()
            } else {
                border
            })
            .text_size(text::MICRO)
            .font_weight(FontWeight::MEDIUM)
            .text_color(if active_filter {
                palette.primary_foreground.into()
            } else {
                fg
            })
            .cursor_pointer()
            .tooltip(mergeon_ui::tooltip(format!(
                "Highlight lineage for {}",
                badge.full_name
            )))
            .on_hover(cx.listener(move |this, &hovered, _, cx| {
                this.set_hovered_branch(hovered, label_hover.clone(), hash_hover.clone(), cx);
            }))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                this.toggle_branch_highlight(label_click.clone(), hash_click.clone(), cx);
            }))
            .child(
                mergeon_ui::icon(icon)
                    .size(px(10.0))
                    .tone(IconTone::Current),
            )
            .child(div().max_w(px(108.0)).truncate().child(badge.label.clone()))
            .into_any_element()
    }

    fn render_working_hub_card(
        &self,
        sr: CanvasRect,
        now: Instant,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = *cx.palette();
        let hub = &self.scene.working_hub;
        let active_pulse = self.animator.wire_flow_phase(now).is_some();
        let is_clean = hub.is_clean();

        let (add_frac, del_frac) =
            proportional_bar_fractions(hub.total_additions as f32, hub.total_deletions as f32);

        let accent: Hsla = if is_clean {
            palette.success.into()
        } else {
            palette.primary.into()
        };

        // When zoomed out, render Working Changes as a compact single-row pill
        // anchored to its wire attachment edge so it never drops over `HEAD`
        // and the dashed connector always meets the pill seamlessly.
        if self.camera.zoom < HUB_COMPACT_ZOOM_THRESHOLD {
            return div()
                .id("canvas-working-hub")
                .absolute()
                .left(px(sr.x))
                .top(px(sr.y))
                .w(px(sr.width))
                .h(px(sr.height))
                .px(px(10.0))
                .overflow_hidden()
                .rounded(Radius::Lg.px(cx))
                .bg(palette.bg_raised)
                .border_1()
                .border_color(if active_pulse {
                    accent
                } else if !is_clean {
                    with_alpha(palette.primary, 0.55)
                } else {
                    palette.border_base.into()
                })
                .shadow(vec![
                    BoxShadow::new(
                        px(0.0),
                        px(2.0),
                        with_alpha(accent, if active_pulse { 0.24 } else { 0.12 }),
                    )
                    .blur_radius(px(10.0)),
                ])
                .when(
                    matches!(self.drag_target, Some(CanvasDragTarget::WorkingHub))
                        && self.drag_moved,
                    |el| el.cursor_grabbing(),
                )
                .when(
                    !(matches!(self.drag_target, Some(CanvasDragTarget::WorkingHub))
                        && self.drag_moved),
                    |el| el.cursor_grab(),
                )
                .flex()
                .items_center()
                .justify_between()
                .gap(px(6.0))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, event: &MouseDownEvent, window, cx| {
                        cx.stop_propagation();
                        this.start_drag(CanvasDragTarget::WorkingHub, event.position, window, cx);
                    }),
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
                    if this.take_suppressed_click() {
                        return;
                    }
                    if this.snapshot.working_tree.files.len() == 1 {
                        let entry = this.snapshot.working_tree.files[0].clone();
                        this.open_working_file_diff(&entry, entry.staged && !entry.unstaged, cx);
                    } else if !this.snapshot.working_tree.files.is_empty() {
                        this.open_working_files_inspector(cx);
                    }
                }))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .min_w_0()
                        .child(
                            div()
                                .size(px(7.0))
                                .flex_shrink_0()
                                .rounded_full()
                                .bg(accent),
                        )
                        .child(
                            div()
                                .truncate()
                                .text_size(text::CAPTION)
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(palette.text_1)
                                .child("Working Changes"),
                        ),
                )
                .child(if is_clean {
                    div()
                        .flex_shrink_0()
                        .px(px(6.0))
                        .py(px(1.5))
                        .rounded(Radius::Sm.px(cx))
                        .bg(palette.success_soft)
                        .text_size(text::MICRO)
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(palette.success_foreground)
                        .child("Clean")
                        .into_any_element()
                } else {
                    div()
                        .flex()
                        .flex_shrink_0()
                        .items_center()
                        .gap(px(4.0))
                        .text_size(text::MICRO)
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(
                            div()
                                .text_color(palette.primary_text)
                                .child(format!("{}f", hub.total_files)),
                        )
                        .child(
                            div()
                                .text_color(palette.diff_add_sign)
                                .child(format!("+{}", hub.total_additions)),
                        )
                        .when(hub.total_deletions > 0, |el| {
                            el.child(
                                div()
                                    .text_color(palette.diff_del_sign)
                                    .child(format!("-{}", hub.total_deletions)),
                            )
                        })
                        .into_any_element()
                })
                .into_any_element();
        }

        div()
            .id("canvas-working-hub")
            .absolute()
            .left(px(sr.x))
            .top(px(sr.y))
            .w(px(sr.width))
            .h(px(sr.height))
            .px(px(12.0))
            .py(px(9.0))
            .overflow_hidden()
            .rounded(Radius::Xl.px(cx))
            .bg(palette.bg_raised)
            .border_1()
            .border_color(if active_pulse {
                accent
            } else if !is_clean {
                with_alpha(palette.primary, 0.55)
            } else {
                palette.border_base.into()
            })
            .shadow(vec![
                BoxShadow::new(
                    px(0.0),
                    px(4.0),
                    with_alpha(accent, if active_pulse { 0.24 } else { 0.12 }),
                )
                .blur_radius(px(16.0)),
            ])
            .when(
                matches!(self.drag_target, Some(CanvasDragTarget::WorkingHub)) && self.drag_moved,
                |el| el.cursor_grabbing(),
            )
            .when(
                !(matches!(self.drag_target, Some(CanvasDragTarget::WorkingHub))
                    && self.drag_moved),
                |el| el.cursor_grab(),
            )
            .flex()
            .flex_col()
            .justify_between()
            .gap(px(6.0))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    this.start_drag(CanvasDragTarget::WorkingHub, event.position, window, cx);
                }),
            )
            .on_click(cx.listener(|this, _, _, cx| {
                cx.stop_propagation();
                if this.take_suppressed_click() {
                    return;
                }
                if this.snapshot.working_tree.files.len() == 1 {
                    let entry = this.snapshot.working_tree.files[0].clone();
                    this.open_working_file_diff(&entry, entry.staged && !entry.unstaged, cx);
                } else if !this.snapshot.working_tree.files.is_empty() {
                    this.open_working_files_inspector(cx);
                }
            }))
            // Header row
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(6.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .child(div().size(px(8.0)).rounded_full().bg(accent))
                            .child(
                                div()
                                    .text_size(text::UI)
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(palette.text_1)
                                    .child("Working Changes"),
                            ),
                    )
                    .child(if is_clean {
                        div()
                            .px(px(6.0))
                            .py(px(1.5))
                            .rounded(Radius::Sm.px(cx))
                            .bg(palette.success_soft)
                            .text_size(text::MICRO)
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(palette.success_soft_foreground)
                            .child("Clean")
                            .into_any_element()
                    } else {
                        let label = if hub.total_files == 1 {
                            "1 file".to_string()
                        } else {
                            format!("{} files", hub.total_files)
                        };
                        div()
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .child(
                                mergeon_ui::button("canvas-hub-collapse-satellites")
                                    .ghost()
                                    .xs()
                                    .label(label)
                                    .trailing_icon(if self.filter.collapse_satellites {
                                        Lucide::ChevronRight
                                    } else {
                                        Lucide::ChevronDown
                                    })
                                    .tooltip(if self.filter.collapse_satellites {
                                        "Show changed files"
                                    } else {
                                        "Collapse changed files"
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.toggle_collapse_satellites(cx);
                                    })),
                            )
                            .into_any_element()
                    }),
            )
            // Stats row
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .text_size(text::CAPTION)
                    .child(if is_clean {
                        div()
                            .text_color(palette.text_3)
                            .child("All changes committed")
                            .into_any_element()
                    } else {
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(palette.diff_add_sign)
                                    .child(format!("+{}", hub.total_additions)),
                            )
                            .child(
                                div()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(palette.diff_del_sign)
                                    .child(format!("-{}", hub.total_deletions)),
                            )
                            .into_any_element()
                    })
                    .when(!is_clean, |el| {
                        el.child(
                            div()
                                .text_size(text::MICRO)
                                .text_color(palette.text_3)
                                .child(format!("{}S · {}U", hub.staged_count, hub.unstaged_count)),
                        )
                    }),
            )
            // Proportional green/red bar
            .child(render_diff_bar(add_frac, del_frac, &palette, 4.0))
            .into_any_element()
    }

    fn render_satellite_card(
        &self,
        sat: &FileSatelliteNode,
        sr: CanvasRect,
        now: Instant,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = *cx.palette();

        let glow = self.animator.file_glow(&sat.path, now);
        let (anim_add, anim_del) =
            self.animator
                .animated_stats(&sat.path, sat.additions, sat.deletions, now);
        let (add_frac, del_frac) = proportional_bar_fractions(anim_add, anim_del);

        let is_open = self.diff_drawer.as_ref().is_some_and(|d| {
            matches!(
                &d.target,
                ObserveDiffTarget::WorkingTree { path, worktree: None, .. }
                if path == &sat.path
            )
        });

        let border_color = if is_open {
            Hsla::from(palette.primary)
        } else if let Some((kind, intensity)) = glow {
            with_alpha(delta_kind_color(kind, &palette), 0.38 + 0.62 * intensity)
        } else {
            palette.border_base.into()
        };

        let path_drag = sat.path.clone();
        let path_click = sat.path.clone();
        let compact_dir = compact_dir_prefix(&sat.dir_prefix, 28);
        let is_being_dragged = matches!(
            &self.drag_target,
            Some(CanvasDragTarget::Satellite(p)) if p == &sat.path && self.drag_moved
        );

        // Between 50% and 78% zoom, render satellites as crisp single-row pills
        // so 1..5 files stay readable and never touch each other or the Hub.
        if self.camera.zoom < SATELLITE_COMPACT_ZOOM_THRESHOLD {
            return div()
                .id(SharedString::from(format!("canvas-sat-{}", sat.path)))
                .absolute()
                .left(px(sr.x))
                .top(px(sr.y))
                .w(px(sr.width))
                .h(px(sr.height))
                .px(px(7.0))
                .rounded(Radius::Md.px(cx))
                .bg(if is_open {
                    palette.bg_raised
                } else {
                    palette.card
                })
                .border_1()
                .border_color(if is_being_dragged {
                    Hsla::from(palette.primary)
                } else {
                    border_color
                })
                .shadow(vec![
                    BoxShadow::new(px(0.0), px(1.5), palette.shadow_raised.into())
                        .blur_radius(px(4.0)),
                ])
                .overflow_hidden()
                .when(is_being_dragged, |el| el.cursor_grabbing())
                .when(!is_being_dragged, |el| el.cursor_grab())
                .flex()
                .items_center()
                .justify_between()
                .gap(px(5.0))
                .tooltip(mergeon_ui::tooltip(sat.path.clone()))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                        cx.stop_propagation();
                        this.start_drag(
                            CanvasDragTarget::Satellite(path_drag.clone()),
                            event.position,
                            window,
                            cx,
                        );
                    }),
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    if this.take_suppressed_click() {
                        return;
                    }
                    if let Some(entry) = this
                        .snapshot
                        .working_tree
                        .files
                        .iter()
                        .find(|f| f.path == path_click)
                        .cloned()
                    {
                        let staged = entry.staged && !entry.unstaged;
                        this.open_working_file_diff(&entry, staged, cx);
                    }
                }))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(5.0))
                        .min_w_0()
                        .child(mergeon_ui::status_badge(&sat.status))
                        .child(
                            div()
                                .truncate()
                                .text_size(text::MICRO)
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(palette.text_1)
                                .child(sat.basename.clone()),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_shrink_0()
                        .items_center()
                        .gap(px(3.0))
                        .text_size(text::MICRO)
                        .font_weight(FontWeight::SEMIBOLD)
                        .when(sat.additions > 0, |el| {
                            el.child(
                                div()
                                    .text_color(palette.diff_add_sign)
                                    .child(format!("+{}", sat.additions)),
                            )
                        })
                        .when(sat.deletions > 0, |el| {
                            el.child(
                                div()
                                    .text_color(palette.diff_del_sign)
                                    .child(format!("-{}", sat.deletions)),
                            )
                        }),
                )
                .into_any_element();
        }

        div()
            .id(SharedString::from(format!("canvas-sat-{}", sat.path)))
            .absolute()
            .left(px(sr.x))
            .top(px(sr.y))
            .w(px(sr.width))
            .h(px(sr.height))
            .px(px(9.0))
            .py(px(5.0))
            .overflow_hidden()
            .rounded(Radius::Lg.px(cx))
            .bg(if is_open {
                palette.bg_raised
            } else {
                palette.card
            })
            .border_1()
            .border_color(if is_being_dragged {
                Hsla::from(palette.primary)
            } else {
                border_color
            })
            .shadow(vec![
                BoxShadow::new(px(0.0), px(2.0), palette.shadow_raised.into()).blur_radius(px(6.0)),
            ])
            .when(is_being_dragged, |el| el.cursor_grabbing())
            .when(!is_being_dragged, |el| el.cursor_grab())
            .flex()
            .flex_col()
            .justify_between()
            .gap(px(5.0))
            .tooltip(mergeon_ui::tooltip(sat.path.clone()))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    this.start_drag(
                        CanvasDragTarget::Satellite(path_drag.clone()),
                        event.position,
                        window,
                        cx,
                    );
                }),
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                if this.take_suppressed_click() {
                    return;
                }
                if let Some(entry) = this
                    .snapshot
                    .working_tree
                    .files
                    .iter()
                    .find(|f| f.path == path_click)
                    .cloned()
                {
                    let staged = entry.staged && !entry.unstaged;
                    this.open_working_file_diff(&entry, staged, cx);
                }
            }))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(6.0))
                    .min_w_0()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .min_w_0()
                            .child(mergeon_ui::status_badge(&sat.status))
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .min_w_0()
                                    .child(
                                        div()
                                            .truncate()
                                            .text_size(text::UI)
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(palette.text_1)
                                            .child(sat.basename.clone()),
                                    )
                                    .when(!compact_dir.is_empty(), |el| {
                                        el.child(
                                            div()
                                                .truncate()
                                                .text_size(text::MICRO)
                                                .text_color(palette.text_3)
                                                .child(compact_dir),
                                        )
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_shrink_0()
                            .items_center()
                            .gap(px(4.0))
                            .text_size(text::MICRO)
                            .font_weight(FontWeight::SEMIBOLD)
                            .when(sat.additions > 0, |el| {
                                el.child(
                                    div()
                                        .text_color(palette.diff_add_sign)
                                        .child(format!("+{}", sat.additions)),
                                )
                            })
                            .when(sat.deletions > 0, |el| {
                                el.child(
                                    div()
                                        .text_color(palette.diff_del_sign)
                                        .child(format!("-{}", sat.deletions)),
                                )
                            }),
                    ),
            )
            .child(render_diff_bar(add_frac, del_frac, &palette, 3.0))
            .into_any_element()
    }

    fn render_floating_delta(
        &self,
        sat: &FileSatelliteNode,
        floater: &crate::anim::FloatingDelta,
        now: Instant,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = *cx.palette();
        let (sx, sy) = self
            .camera
            .world_to_screen((sat.rect.right() - 62.0, sat.rect.y - 6.0));
        let y_off = floater.y_offset(now);
        let opacity = floater.opacity(now);

        let mut parts = Vec::new();
        if floater.delta_add > 0 {
            parts.push((
                format!("+{}", floater.delta_add),
                Hsla::from(palette.diff_add_sign),
            ));
        } else if floater.delta_add < 0 {
            parts.push((format!("{}", floater.delta_add), Hsla::from(palette.text_2)));
        }
        if floater.delta_del > 0 {
            parts.push((
                format!("-{}", floater.delta_del),
                Hsla::from(palette.diff_del_sign),
            ));
        } else if floater.delta_del < 0 {
            parts.push((
                format!("+{} del", -floater.delta_del),
                Hsla::from(palette.text_2),
            ));
        }

        div()
            .id(SharedString::from(format!("canvas-floater-{}", floater.id)))
            .absolute()
            .left(px(sx))
            .top(px(sy + y_off))
            .opacity(opacity)
            .px(px(6.0))
            .py(px(2.0))
            .rounded(Radius::Md.px(cx))
            .bg(palette.bg_raised)
            .border_1()
            .border_color(palette.floating_border)
            .shadow(floating_shadow(cx))
            .flex()
            .items_center()
            .gap(px(4.0))
            .text_size(text::MICRO)
            .font_weight(FontWeight::SEMIBOLD)
            .children(
                parts
                    .into_iter()
                    .map(|(label, color)| div().text_color(color).child(label)),
            )
            .into_any_element()
    }

    fn render_overflow_card(
        &self,
        rect: CanvasRect,
        overflow_count: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = *cx.palette();
        let (sx, sy) = self.camera.world_to_screen((rect.x, rect.y));
        let w = (rect.width * self.camera.zoom).max(160.0);

        div()
            .id("canvas-sat-overflow")
            .absolute()
            .left(px(sx))
            .top(px(sy))
            .w(px(w))
            .px(px(10.0))
            .py(px(6.0))
            .rounded(Radius::Lg.px(cx))
            .bg(palette.bg_raised)
            .border_1()
            .border_color(palette.border_base)
            .cursor_pointer()
            .flex()
            .items_center()
            .justify_between()
            .text_size(text::CAPTION)
            .font_weight(FontWeight::MEDIUM)
            .text_color(palette.primary_text)
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(|this, _, _, cx| {
                cx.stop_propagation();
                this.open_working_files_inspector(cx);
            }))
            .child(format!("+{overflow_count} more files"))
            .child(
                mergeon_ui::icon(Lucide::List)
                    .size(px(12.0))
                    .tone(IconTone::Active),
            )
            .into_any_element()
    }

    // -----------------------------------------------------------------------
    // Floating Minimalist HUD (Top-Left & Top-Right)
    // -----------------------------------------------------------------------

    fn render_top_left_hud(&self, cx: &mut Context<Self>) -> AnyElement {
        let palette = *cx.palette();
        let (dot_color, conn_label): (Hsla, String) = match &self.connection {
            ObserveConnectionState::Local => (palette.success.into(), "Live".to_string()),
            ObserveConnectionState::Live { latency_ms } => {
                let host = match &self.source_kind {
                    ObserveSourceKind::Remote { host_label, .. } => host_label.as_str(),
                    ObserveSourceKind::Local => "Live",
                };
                let label = match latency_ms {
                    Some(ms) => format!("{host} · {ms}ms"),
                    None => host.to_string(),
                };
                (palette.success.into(), label)
            }
            ObserveConnectionState::Connecting => {
                (palette.warning.into(), "Connecting…".to_string())
            }
            ObserveConnectionState::Reconnecting { attempt, .. } => (
                palette.warning.into(),
                format!("Reconnecting (#{attempt})…"),
            ),
            ObserveConnectionState::Offline { .. } => {
                (palette.destructive.into(), "Offline".to_string())
            }
        };

        let repo_name = if self.snapshot.repo_name.is_empty() {
            "Repository".to_string()
        } else {
            self.snapshot.repo_name.clone()
        };
        let branch_name = if self.snapshot.current_branch.is_empty() {
            "HEAD".to_string()
        } else {
            self.snapshot.current_branch.clone()
        };
        let hub = &self.scene.working_hub;
        let (add_frac, del_frac) =
            proportional_bar_fractions(hub.total_additions as f32, hub.total_deletions as f32);

        div()
            .id("canvas-hud-left")
            .absolute()
            .top(px(14.0))
            .left(px(14.0))
            .flex()
            .items_center()
            .gap(px(8.0))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .floating_surface(cx)
                    .px(px(12.0))
                    .py(px(6.0))
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    // Connection indicator
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .child(div().size(px(8.0)).rounded_full().bg(dot_color))
                            .child(
                                div()
                                    .text_size(text::CAPTION)
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(palette.text_1)
                                    .child(conn_label),
                            ),
                    )
                    .child(div().w(px(1.0)).h(px(14.0)).bg(palette.border))
                    // Repo name
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(5.0))
                            .child(
                                mergeon_ui::icon(Lucide::FolderGit2)
                                    .size(px(13.0))
                                    .tone(IconTone::Muted),
                            )
                            .child(
                                div()
                                    .text_size(text::UI)
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(palette.text_1)
                                    .child(repo_name),
                            ),
                    )
                    // Current branch pill
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(4.0))
                            .px(px(6.0))
                            .py(px(2.0))
                            .rounded(Radius::Sm.px(cx))
                            .bg(palette.primary_soft)
                            .border_1()
                            .border_color(palette.primary_soft_border)
                            .text_size(text::CAPTION)
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(palette.primary_soft_foreground)
                            .child(
                                mergeon_ui::icon(Lucide::GitBranch)
                                    .size(px(11.0))
                                    .tone(IconTone::Current),
                            )
                            .child(branch_name),
                    )
                    .child(div().w(px(1.0)).h(px(14.0)).bg(palette.border))
                    // Uncommitted +A -D summary
                    .child(if hub.is_clean() {
                        div()
                            .text_size(text::CAPTION)
                            .text_color(palette.text_3)
                            .child("Clean")
                            .into_any_element()
                    } else {
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .text_size(text::CAPTION)
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(palette.diff_add_sign)
                                    .child(format!("+{}", hub.total_additions)),
                            )
                            .child(
                                div()
                                    .text_size(text::CAPTION)
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(palette.diff_del_sign)
                                    .child(format!("-{}", hub.total_deletions)),
                            )
                            .child(
                                div()
                                    .w(px(42.0))
                                    .child(render_diff_bar(add_frac, del_frac, &palette, 4.0)),
                            )
                            .into_any_element()
                    }),
            )
            // Compact Filter pill button (opens Scope / Depth / Display popover)
            .child({
                let is_custom_filter = !self.filter.is_default();
                let shown = self.scene.commits.len();
                let total = self.scene.total_snapshot_commits;
                let base_summary = self.filter.summary_label(&self.snapshot);
                let filter_summary = if total > 0 && shown < total {
                    format!("{base_summary} ({shown}/{total})")
                } else {
                    base_summary
                };
                div()
                    .floating_surface(cx)
                    .px(px(4.0))
                    .py(px(3.0))
                    .when(self.filter_popover_open || is_custom_filter, |el| {
                        el.border_color(palette.primary_soft_border)
                    })
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(
                        mergeon_ui::button("canvas-filter-trigger")
                            .ghost()
                            .xs()
                            .icon(Lucide::ListFilter)
                            .label(filter_summary)
                            .trailing_icon(if self.filter_popover_open {
                                Lucide::ChevronUp
                            } else {
                                Lucide::ChevronDown
                            })
                            .selected(self.filter_popover_open || is_custom_filter)
                            .tooltip("Filter Canvas scope, depth & worktrees (F)")
                            .on_click(cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.filter_popover_open = !this.filter_popover_open;
                                if this.filter_popover_open {
                                    this.worktree_popover_open = false;
                                }
                                cx.notify();
                            })),
                    )
            })
            // Worktree Switcher pill (shown when linked worktrees exist or one is active)
            .when(
                self.snapshot.worktrees.len() > 1 || self.selected_worktree.is_some(),
                |el| {
                    let has_active_wt = self.selected_worktree.is_some();
                    let wt_label = if let Some(active_name) =
                        self.worktree_display_name(self.selected_worktree.as_deref())
                    {
                        active_name
                    } else {
                        format!("{} worktrees", self.snapshot.worktrees.len())
                    };
                    el.child(
                        div()
                            .floating_surface(cx)
                            .px(px(4.0))
                            .py(px(3.0))
                            .when(self.worktree_popover_open || has_active_wt, |s| {
                                s.border_color(palette.primary_soft_border)
                            })
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .child(
                                mergeon_ui::button("canvas-worktree-trigger")
                                    .ghost()
                                    .xs()
                                    .icon(Lucide::FolderTree)
                                    .label(wt_label)
                                    .trailing_icon(if self.worktree_popover_open {
                                        Lucide::ChevronUp
                                    } else {
                                        Lucide::ChevronDown
                                    })
                                    .selected(self.worktree_popover_open || has_active_wt)
                                    .tooltip("Switch inspected worktree (W)")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.worktree_popover_open = !this.worktree_popover_open;
                                        if this.worktree_popover_open {
                                            this.filter_popover_open = false;
                                        }
                                        cx.notify();
                                    })),
                            ),
                    )
                },
            )
            // Live Net Branch Diff pill button (PR-style base...working tree diff)
            .child({
                let branch_diff_open = matches!(self.inspector, Some(InspectorPanel::WorkingFiles))
                    && self.inspector_tab == ChangesInspectorTab::BranchNet;
                let branch_diff_label = match &self.branch_diff_state {
                    BranchDiffState::Ready(diff) if branch_diff_open => {
                        format!("vs {} ({})", diff.base_ref, diff.files.len())
                    }
                    BranchDiffState::Ready(diff) => format!("vs {}", diff.base_ref),
                    _ => "Branch Diff".to_string(),
                };
                div()
                    .floating_surface(cx)
                    .px(px(4.0))
                    .py(px(3.0))
                    .when(branch_diff_open, |s| {
                        s.border_color(palette.primary_soft_border)
                    })
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(
                        mergeon_ui::button("canvas-branch-diff-trigger")
                            .ghost()
                            .xs()
                            .icon(Lucide::GitCompareArrows)
                            .label(branch_diff_label)
                            .selected(branch_diff_open)
                            .tooltip("Live net branch diff vs base branch (B)")
                            .on_click(cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.toggle_branch_diff_inspector(cx);
                            })),
                    )
            })
            // Active branch lineage filter chip
            .when_some(self.highlighted_branch.clone(), |el, highlight| {
                el.child(
                    div()
                        .id("canvas-clear-branch-filter")
                        .floating_surface(cx)
                        .px(px(10.0))
                        .py(px(6.0))
                        .cursor_pointer()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .text_size(text::CAPTION)
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(palette.primary_text)
                        .on_click(cx.listener(|this, _, _, cx| {
                            cx.stop_propagation();
                            this.highlighted_branch = None;
                            cx.notify();
                        }))
                        .child(format!("Lineage: {}", highlight.label))
                        .child(
                            mergeon_ui::icon(Lucide::X)
                                .size(px(12.0))
                                .tone(IconTone::Active),
                        ),
                )
            })
            .into_any_element()
    }

    fn render_worktree_popover(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.worktree_popover_open {
            return None;
        }
        let palette = *cx.palette();
        let mut worktrees = self.snapshot.worktrees.clone();
        // Show the main/current checkout first, then linked worktrees sorted by name.
        worktrees.sort_by(|a, b| {
            b.is_current
                .cmp(&a.is_current)
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });

        let rows: Vec<AnyElement> = worktrees
            .into_iter()
            .map(|wt| {
                let is_active = if wt.is_current {
                    self.selected_worktree.is_none()
                } else {
                    self.selected_worktree.as_deref() == Some(wt.path.as_str())
                };
                let (primary_title, secondary_label) =
                    worktree_display_labels(&wt.name, wt.branch.as_deref());
                let is_clean = wt.dirty_files == 0;
                let wt_target = if wt.is_current {
                    None
                } else {
                    Some(wt.path.clone())
                };
                let id = SharedString::from(format!("canvas-wt-pick-{}", wt.path));

                div()
                    .id(id)
                    .px(px(8.0))
                    .py(px(6.0))
                    .rounded(Radius::Md.px(cx))
                    .bg(if is_active {
                        palette.primary_soft.into()
                    } else {
                        transparent_black()
                    })
                    .hover(|s| s.bg(palette.bg_hover))
                    .cursor_pointer()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .tooltip(mergeon_ui::tooltip(wt.path.clone()))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.select_worktree_with_tab(wt_target.clone(), None, cx);
                    }))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(6.0))
                            .min_w_0()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.0))
                                    .min_w_0()
                                    .child(
                                        mergeon_ui::icon(if wt.is_current {
                                            Lucide::FolderGit2
                                        } else {
                                            Lucide::FolderTree
                                        })
                                        .size(px(12.0))
                                        .tone(
                                            if is_active {
                                                IconTone::Active
                                            } else {
                                                IconTone::Muted
                                            },
                                        ),
                                    )
                                    .child(
                                        div()
                                            .truncate()
                                            .text_size(text::UI)
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(if is_active {
                                                palette.primary_soft_foreground
                                            } else {
                                                palette.text_1
                                            })
                                            .child(primary_title),
                                    )
                                    .when(wt.is_current, |el| {
                                        el.child(
                                            div()
                                                .flex_shrink_0()
                                                .px(px(5.0))
                                                .py(px(1.0))
                                                .rounded(Radius::Sm.px(cx))
                                                .bg(palette.bg_inset)
                                                .text_size(text::MICRO)
                                                .text_color(palette.text_3)
                                                .child("Root"),
                                        )
                                    }),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_shrink_0()
                                    .items_center()
                                    .gap(px(5.0))
                                    .child(
                                        div()
                                            .px(px(5.0))
                                            .py(px(1.0))
                                            .rounded(Radius::Sm.px(cx))
                                            .bg(if is_clean {
                                                palette.info_soft
                                            } else {
                                                palette.warning_soft
                                            })
                                            .text_size(text::MICRO)
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(if is_clean {
                                                palette.info_foreground
                                            } else {
                                                palette.warning_soft_foreground
                                            })
                                            .child(if is_clean {
                                                "Clean".to_string()
                                            } else {
                                                format!("{}f", wt.dirty_files)
                                            }),
                                    )
                                    .when(is_active, |el| {
                                        el.child(
                                            mergeon_ui::icon(Lucide::Check)
                                                .size(px(12.0))
                                                .tone(IconTone::Active),
                                        )
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(6.0))
                            .pl(px(18.0))
                            .min_w_0()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(4.0))
                                    .min_w_0()
                                    .text_size(text::MICRO)
                                    .text_color(palette.text_3)
                                    .child(
                                        mergeon_ui::icon(Lucide::GitBranch)
                                            .size(px(10.0))
                                            .tone(IconTone::Muted),
                                    )
                                    .child(div().truncate().child(secondary_label)),
                            )
                            .when(!is_clean && (wt.additions > 0 || wt.deletions > 0), |el| {
                                el.child(
                                    div()
                                        .flex()
                                        .flex_shrink_0()
                                        .items_center()
                                        .gap(px(4.0))
                                        .text_size(text::MICRO)
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .when(wt.additions > 0, |s| {
                                            s.child(
                                                div()
                                                    .text_color(palette.diff_add_sign)
                                                    .child(format!("+{}", wt.additions)),
                                            )
                                        })
                                        .when(wt.deletions > 0, |s| {
                                            s.child(
                                                div()
                                                    .text_color(palette.diff_del_sign)
                                                    .child(format!("-{}", wt.deletions)),
                                            )
                                        }),
                                )
                            }),
                    )
                    .into_any_element()
            })
            .collect();

        Some(
            div()
                .id("canvas-worktree-popover")
                .absolute()
                .top(px(56.0))
                .left(px(14.0))
                .w(px(330.0))
                .max_h(px(360.0))
                .floating_surface(cx)
                .overflow_hidden()
                .flex()
                .flex_col()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_scroll_wheel(|_, _, cx| cx.stop_propagation())
                .child(
                    div()
                        .px(px(12.0))
                        .py(px(8.0))
                        .border_b_1()
                        .border_color(palette.border_hair)
                        .bg(palette.bg_inset)
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(6.0))
                                .text_size(text::CAPTION)
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(palette.text_1)
                                .child(
                                    mergeon_ui::icon(Lucide::FolderTree)
                                        .size(px(12.0))
                                        .tone(IconTone::Muted),
                                )
                                .child("Inspect Worktree"),
                        )
                        .child(
                            mergeon_ui::button("canvas-wt-popover-close")
                                .ghost()
                                .xs()
                                .icon(Lucide::X)
                                .tooltip("Close (Esc)")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.worktree_popover_open = false;
                                    cx.notify();
                                })),
                        ),
                )
                .child(
                    div()
                        .id("canvas-wt-popover-list")
                        .p(px(6.0))
                        .overflow_y_scroll()
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .children(rows),
                )
                .into_any_element(),
        )
    }

    fn render_filter_popover(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.filter_popover_open {
            return None;
        }
        let palette = *cx.palette();
        let is_default = self.filter.is_default();
        let linked_worktree_count = self
            .snapshot
            .worktrees
            .iter()
            .filter(|w| !w.is_current)
            .count();
        let local_branches = CanvasFilter::available_local_branches(&self.snapshot);
        let active_base_branch = self.filter.resolved_base_branch(&self.snapshot);
        let is_derived_scope = matches!(self.filter.scope, CanvasScope::BranchAndDerived { .. });

        let scope_btn = |id: &'static str,
                         label: &'static str,
                         selected: bool,
                         target_scope: CanvasScope,
                         cx: &mut Context<Self>| {
            mergeon_ui::button(id)
                .ghost()
                .xs()
                .label(label)
                .selected(selected)
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.set_scope(target_scope.clone(), cx);
                }))
        };

        let depth_btn = |id: &'static str,
                         label: &'static str,
                         target_depth: CanvasDepth,
                         selected: bool,
                         cx: &mut Context<Self>| {
            mergeon_ui::button(id)
                .ghost()
                .xs()
                .label(label)
                .selected(selected)
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.set_depth(target_depth, cx);
                }))
        };

        let mut base_branch_chips: Vec<AnyElement> = Vec::new();
        if is_derived_scope {
            for branch in local_branches.into_iter().take(10) {
                let is_sel = active_base_branch.as_deref() == Some(branch.as_str());
                let branch_for_click = branch.clone();
                base_branch_chips.push(
                    div()
                        .id(SharedString::from(format!("canvas-base-branch-{branch}")))
                        .px(px(7.0))
                        .py(px(2.5))
                        .rounded(Radius::Sm.px(cx))
                        .bg(if is_sel {
                            palette.primary_soft
                        } else {
                            palette.bg_inset
                        })
                        .border_1()
                        .border_color(if is_sel {
                            palette.primary_soft_border
                        } else {
                            palette.border_hair
                        })
                        .text_size(text::MICRO)
                        .font_weight(if is_sel {
                            FontWeight::SEMIBOLD
                        } else {
                            FontWeight::MEDIUM
                        })
                        .text_color(if is_sel {
                            palette.primary_soft_foreground
                        } else {
                            palette.text_2
                        })
                        .cursor_pointer()
                        .hover(|s| s.bg(palette.bg_hover))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.set_scope(
                                CanvasScope::BranchAndDerived {
                                    base_branch: Some(branch_for_click.clone()),
                                },
                                cx,
                            );
                        }))
                        .child(branch)
                        .into_any_element(),
                );
            }
        }

        let toggle_row = |id: &'static str,
                          label: String,
                          enabled: bool,
                          on_toggle: fn(&mut Self, &mut Context<Self>),
                          cx: &mut Context<Self>| {
            div()
                .px(px(6.0))
                .py(px(4.0))
                .rounded(Radius::Md.px(cx))
                .hover(|s| s.bg(palette.bg_hover))
                .child(
                    mergeon_ui::checkbox(id)
                        .label(label)
                        .checked(enabled)
                        .on_change(cx.listener(move |this, _: &bool, _, cx| {
                            on_toggle(this, cx);
                        })),
                )
        };

        let shown = self.scene.commits.len();
        let total = self.scene.total_snapshot_commits;
        let worktrees_toggle_label = if linked_worktree_count > 0 {
            format!("Show linked worktrees ({linked_worktree_count})")
        } else {
            "Show linked worktrees".to_string()
        };

        Some(
            div()
                .id("canvas-filter-popover")
                .absolute()
                .top(px(56.0))
                .left(px(14.0))
                .w(px(332.0))
                .floating_surface(cx)
                .p(px(12.0))
                .flex()
                .flex_col()
                .gap(px(10.0))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_scroll_wheel(|_, _, cx| cx.stop_propagation())
                // Section 1: Scope
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(5.0))
                        .child(
                            div()
                                .text_size(text::MICRO)
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(palette.text_3)
                                .child("BRANCH SCOPE"),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .gap(px(4.0))
                                .child(scope_btn(
                                    "canvas-scope-all",
                                    "All",
                                    matches!(self.filter.scope, CanvasScope::AllBranches),
                                    CanvasScope::AllBranches,
                                    cx,
                                ))
                                .child(scope_btn(
                                    "canvas-scope-derived",
                                    "Branch + derived",
                                    is_derived_scope,
                                    CanvasScope::BranchAndDerived {
                                        base_branch: active_base_branch.clone(),
                                    },
                                    cx,
                                ))
                                .child(scope_btn(
                                    "canvas-scope-current",
                                    "Current",
                                    matches!(self.filter.scope, CanvasScope::CurrentBranch),
                                    CanvasScope::CurrentBranch,
                                    cx,
                                ))
                                .child(scope_btn(
                                    "canvas-scope-worktrees",
                                    "Worktrees",
                                    matches!(self.filter.scope, CanvasScope::ActiveWorktrees),
                                    CanvasScope::ActiveWorktrees,
                                    cx,
                                )),
                        )
                        .when(is_derived_scope && !base_branch_chips.is_empty(), |el| {
                            el.child(
                                div()
                                    .pt(px(4.0))
                                    .flex()
                                    .flex_col()
                                    .gap(px(4.0))
                                    .child(
                                        div()
                                            .text_size(text::MICRO)
                                            .text_color(palette.text_3)
                                            .child("Base branch"),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_wrap()
                                            .gap(px(4.0))
                                            .children(base_branch_chips),
                                    ),
                            )
                        }),
                )
                .child(div().h(px(1.0)).w_full().bg(palette.border_hair))
                // Section 2: History Depth
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(5.0))
                        .child(
                            div()
                                .text_size(text::MICRO)
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(palette.text_3)
                                .child("COMMIT DEPTH"),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .gap(px(4.0))
                                .child(depth_btn(
                                    "canvas-depth-5",
                                    "5",
                                    CanvasDepth::Count(5),
                                    self.filter.depth == CanvasDepth::Count(5),
                                    cx,
                                ))
                                .child(depth_btn(
                                    "canvas-depth-10",
                                    "10",
                                    CanvasDepth::Count(10),
                                    self.filter.depth == CanvasDepth::Count(10),
                                    cx,
                                ))
                                .child(depth_btn(
                                    "canvas-depth-25",
                                    "25",
                                    CanvasDepth::Count(25),
                                    self.filter.depth == CanvasDepth::Count(25),
                                    cx,
                                ))
                                .child(depth_btn(
                                    "canvas-depth-50",
                                    "50",
                                    CanvasDepth::Count(50),
                                    self.filter.depth == CanvasDepth::Count(50),
                                    cx,
                                ))
                                .child(depth_btn(
                                    "canvas-depth-120",
                                    "120",
                                    CanvasDepth::Count(120),
                                    self.filter.depth == CanvasDepth::Count(120),
                                    cx,
                                ))
                                .child(depth_btn(
                                    "canvas-depth-since-base",
                                    "Since base",
                                    CanvasDepth::SinceBase,
                                    self.filter.depth == CanvasDepth::SinceBase,
                                    cx,
                                )),
                        ),
                )
                .child(div().h(px(1.0)).w_full().bg(palette.border_hair))
                // Section 3: Display toggles
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .child(toggle_row(
                            "canvas-toggle-hide-remote",
                            "Hide remote-only branches".to_string(),
                            self.filter.hide_remote_only,
                            Self::toggle_hide_remote_only,
                            cx,
                        ))
                        .child(toggle_row(
                            "canvas-toggle-worktrees",
                            worktrees_toggle_label,
                            self.filter.show_worktrees,
                            Self::toggle_show_worktrees,
                            cx,
                        ))
                        .child(toggle_row(
                            "canvas-toggle-commit-details",
                            "Show commit details".to_string(),
                            self.filter.show_commit_details,
                            Self::toggle_commit_details,
                            cx,
                        ))
                        .child(toggle_row(
                            "canvas-toggle-collapse-sats",
                            "Collapse changed files".to_string(),
                            self.filter.collapse_satellites,
                            Self::toggle_collapse_satellites,
                            cx,
                        ))
                        .child(toggle_row(
                            "canvas-toggle-reduced-motion",
                            "Reduce animations & camera easing".to_string(),
                            self.animator.reduced_motion,
                            Self::toggle_reduced_motion,
                            cx,
                        )),
                )
                // Footer: count summary + reset
                .child(
                    div()
                        .pt(px(6.0))
                        .border_t_1()
                        .border_color(palette.border_hair)
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(text::MICRO)
                                .text_color(palette.text_3)
                                .child(format!("Showing {shown} of {total} commits")),
                        )
                        .when(!is_default, |el| {
                            el.child(
                                mergeon_ui::button("canvas-filter-reset")
                                    .ghost()
                                    .xs()
                                    .icon(Lucide::RotateCcw)
                                    .label("Reset")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.reset_filter(cx);
                                    })),
                            )
                        }),
                )
                .into_any_element(),
        )
    }

    fn render_top_right_hud(&self, cx: &mut Context<Self>) -> AnyElement {
        let palette = *cx.palette();
        let zoom_pct = format!("{}%", (self.camera.target_zoom * 100.0).round() as i32);
        let orient_icon = match self.orientation {
            CanvasOrientation::Horizontal => Lucide::GitCommitHorizontal,
            CanvasOrientation::Vertical => Lucide::GitCommitVertical,
        };

        div()
            .id("canvas-hud-right")
            .absolute()
            .top(px(14.0))
            .right(px(14.0))
            .floating_surface(cx)
            .px(px(6.0))
            .py(px(4.0))
            .flex()
            .items_center()
            .gap(px(4.0))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            // Orientation toggle
            .child(
                mergeon_ui::button("canvas-toggle-orientation")
                    .ghost()
                    .xs()
                    .icon(orient_icon)
                    .label(self.orientation.label())
                    .tooltip("Switch Horizontal / Vertical layout (H)")
                    .on_click(cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        this.toggle_orientation(cx);
                    })),
            )
            .child(div().w(px(1.0)).h(px(14.0)).bg(palette.border))
            // Center HEAD
            .child(
                mergeon_ui::button("canvas-center-head")
                    .ghost()
                    .xs()
                    .icon(Lucide::CircleDot)
                    .label("HEAD")
                    .tooltip("Center camera on HEAD (0)")
                    .on_click(cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        this.center_on_head(cx);
                    })),
            )
            // Tidy layout reset (appears when any card/hub/satellite has been dragged)
            .when(!self.manual_offsets.is_empty(), |el| {
                el.child(
                    mergeon_ui::button("canvas-tidy-layout")
                        .ghost()
                        .xs()
                        .icon(Lucide::RotateCcw)
                        .label("Tidy")
                        .tooltip("Reset moved cards to automatic layout (R)")
                        .on_click(cx.listener(|this, _, _, cx| {
                            cx.stop_propagation();
                            this.reset_manual_layout(cx);
                        })),
                )
            })
            .child(div().w(px(1.0)).h(px(14.0)).bg(palette.border))
            // Zoom - / 100% / +
            .child(
                mergeon_ui::button("canvas-zoom-out")
                    .ghost()
                    .xs()
                    .icon(Lucide::Minus)
                    .tooltip("Zoom out (-)")
                    .on_click(cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        this.zoom_step(1.0 / 1.2, cx);
                    })),
            )
            .child(
                mergeon_ui::button("canvas-zoom-reset")
                    .ghost()
                    .xs()
                    .label(zoom_pct)
                    .tooltip("Reset zoom to 100%")
                    .on_click(cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        this.reset_zoom(cx);
                    })),
            )
            .child(
                mergeon_ui::button("canvas-zoom-in")
                    .ghost()
                    .xs()
                    .icon(Lucide::Plus)
                    .tooltip("Zoom in (+)")
                    .on_click(cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        this.zoom_step(1.2, cx);
                    })),
            )
            .child(div().w(px(1.0)).h(px(14.0)).bg(palette.border))
            // Zen mode toggle
            .child(
                mergeon_ui::button("canvas-zen-mode")
                    .ghost()
                    .xs()
                    .icon(Lucide::Minimize2)
                    .label(if self.zen_mode { "Exit Zen" } else { "Zen" })
                    .selected(self.zen_mode)
                    .tooltip("Toggle Zen Mode (Z / Esc to exit)")
                    .on_click(cx.listener(|_, _, _, cx| {
                        cx.stop_propagation();
                        cx.emit(CanvasViewEvent::ToggleZenMode);
                    })),
            )
            // Refresh button
            .child(
                mergeon_ui::button("canvas-refresh")
                    .ghost()
                    .xs()
                    .icon(Lucide::RefreshCw)
                    .tooltip("Refresh canvas snapshot")
                    .on_click(cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        this.refresh(cx);
                    })),
            )
            .into_any_element()
    }

    // -----------------------------------------------------------------------
    // Bottom-Left Floating Inspector (Selected Commit or All Working Files)
    // -----------------------------------------------------------------------

    fn render_inspector(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        match self.inspector.as_ref()? {
            InspectorPanel::Commit(full_hash) => {
                let commit = self.scene.commit_by_hash(full_hash)?;
                Some(self.render_commit_inspector(commit, cx))
            }
            InspectorPanel::WorkingFiles => Some(self.render_working_files_inspector(cx)),
        }
    }

    fn render_commit_inspector(
        &self,
        commit: &CommitCardNode,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = *cx.palette();
        let mono = code_font_family(cx);
        let commit_hash = commit.full_hash.clone();
        let short_hash = commit.hash.clone();
        let badges: Vec<AnyElement> = commit
            .refs
            .iter()
            .map(|b| self.render_branch_pill(b, &commit.full_hash, cx))
            .collect();

        let files_body = match &self.commit_files_state {
            CommitFilesState::Idle | CommitFilesState::Loading => div()
                .py(px(14.0))
                .flex()
                .items_center()
                .justify_center()
                .gap(px(8.0))
                .text_size(text::CAPTION)
                .text_color(palette.text_3)
                .child(
                    mergeon_ui::spinner()
                        .size(SpinnerSize::Sm)
                        .color(SpinnerColor::Primary),
                )
                .child("Loading changed files…")
                .into_any_element(),
            CommitFilesState::Error(err) => div()
                .py(px(10.0))
                .text_size(text::CAPTION)
                .text_color(palette.destructive_foreground)
                .child(format!("Could not load files: {err}"))
                .into_any_element(),
            CommitFilesState::Ready(files) if files.is_empty() => div()
                .py(px(10.0))
                .text_size(text::CAPTION)
                .text_color(palette.text_3)
                .child("No file changes in this commit.")
                .into_any_element(),
            CommitFilesState::Ready(files) => {
                let rows: Vec<AnyElement> = files
                    .iter()
                    .map(|file| {
                        let file_clone = file.clone();
                        let ch = commit_hash.clone();
                        let sh = short_hash.clone();
                        let (dir, name) = split_path(&file.path);
                        let is_open = self.diff_drawer.as_ref().is_some_and(|d| {
                            matches!(
                                &d.target,
                                ObserveDiffTarget::CommitFile { commit_hash: h, path }
                                if h == &ch && path == &file.path
                            )
                        });
                        div()
                            .id(SharedString::from(format!("insp-file-{}", file.path)))
                            .px(px(8.0))
                            .py(px(5.0))
                            .rounded(Radius::Md.px(cx))
                            .bg(if is_open {
                                palette.primary_soft.into()
                            } else {
                                transparent_black()
                            })
                            .hover(|style| style.bg(palette.bg_hover))
                            .cursor_pointer()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(8.0))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.open_commit_file_diff(&ch, &sh, &file_clone, cx);
                            }))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.0))
                                    .min_w_0()
                                    .child(mergeon_ui::status_badge(&file.status))
                                    .child(
                                        div()
                                            .flex()
                                            .items_baseline()
                                            .gap(px(4.0))
                                            .min_w_0()
                                            .child(
                                                div()
                                                    .text_size(text::UI)
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(palette.text_1)
                                                    .child(name),
                                            )
                                            .when(!dir.is_empty(), |el| {
                                                el.child(
                                                    div()
                                                        .min_w_0()
                                                        .truncate()
                                                        .text_size(text::MICRO)
                                                        .text_color(palette.text_3)
                                                        .child(dir),
                                                )
                                            }),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_shrink_0()
                                    .items_center()
                                    .gap(px(4.0))
                                    .text_size(text::MICRO)
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .when(file.additions > 0, |el| {
                                        el.child(
                                            div()
                                                .text_color(palette.diff_add_sign)
                                                .child(format!("+{}", file.additions)),
                                        )
                                    })
                                    .when(file.deletions > 0, |el| {
                                        el.child(
                                            div()
                                                .text_color(palette.diff_del_sign)
                                                .child(format!("-{}", file.deletions)),
                                        )
                                    }),
                            )
                            .into_any_element()
                    })
                    .collect();

                div()
                    .id("canvas-inspector-files-scroll")
                    .max_h(px(180.0))
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .children(rows)
                    .into_any_element()
            }
        };

        let files_count_label = match &self.commit_files_state {
            CommitFilesState::Ready(files) => format!("Files changed ({})", files.len()),
            _ => "Files changed".to_string(),
        };

        div()
            .id("canvas-commit-inspector")
            .absolute()
            .bottom(px(14.0))
            .left(px(14.0))
            .w(px(396.0))
            .max_h(px(460.0))
            .floating_surface(cx)
            .flex()
            .flex_col()
            .overflow_hidden()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_scroll_wheel(|_, _, cx| cx.stop_propagation())
            // Header
            .child(
                div()
                    .px(px(12.0))
                    .py(px(8.0))
                    .border_b_1()
                    .border_color(palette.border_hair)
                    .bg(palette.bg_inset)
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .flex_wrap()
                            .gap(px(5.0))
                            .min_w_0()
                            .child(
                                div()
                                    .id("inspector-sha")
                                    .font_family(mono)
                                    .text_size(text::CAPTION)
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(palette.primary_text)
                                    .tooltip(mergeon_ui::tooltip(commit.full_hash.clone()))
                                    .child(commit.hash.clone()),
                            )
                            .children(badges),
                    )
                    .child(
                        mergeon_ui::button("inspector-close")
                            .ghost()
                            .xs()
                            .icon(Lucide::X)
                            .tooltip("Close inspector (Esc)")
                            .on_click(cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.inspector = None;
                                cx.notify();
                            })),
                    ),
            )
            // Body: Title + Full Description + Author/Date + Changed Files
            .child(
                div()
                    .p(px(12.0))
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .min_h_0()
                    .child(
                        div()
                            .text_size(text::TITLE)
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(palette.text_1)
                            .child(commit.title.clone()),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .text_size(text::CAPTION)
                            .text_color(palette.text_3)
                            .child(commit.author.clone())
                            .child(
                                div()
                                    .id("inspector-date")
                                    .tooltip(mergeon_ui::tooltip(commit.full_date.clone()))
                                    .child(commit.relative_date.clone()),
                            ),
                    )
                    .when(!commit.description.is_empty(), |el| {
                        el.child(
                            div()
                                .id("canvas-inspector-body-scroll")
                                .max_h(px(128.0))
                                .overflow_y_scroll()
                                .p(px(8.0))
                                .rounded(Radius::Md.px(cx))
                                .bg(palette.bg_inset)
                                .border_1()
                                .border_color(palette.border_hair)
                                .text_size(text::CAPTION)
                                .line_height(relative(1.45))
                                .text_color(palette.text_2)
                                .child(commit.description.clone()),
                        )
                    })
                    .child(
                        div()
                            .pt(px(4.0))
                            .border_t_1()
                            .border_color(palette.border_hair)
                            .flex()
                            .flex_col()
                            .gap(px(4.0))
                            .child(
                                div()
                                    .text_size(text::CAPTION)
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(palette.text_2)
                                    .child(files_count_label),
                            )
                            .child(files_body),
                    ),
            )
            .into_any_element()
    }

    fn render_working_files_inspector(&self, cx: &mut Context<Self>) -> AnyElement {
        let palette = *cx.palette();
        let active_wt = self.selected_worktree.clone();
        let active_wt_info = self.selected_worktree_info().cloned();
        let wt_title = match &active_wt_info {
            Some(wt) => worktree_display_labels(&wt.name, wt.branch.as_deref()).0,
            None => "Changes".to_string(),
        };
        let active_branch = match &active_wt_info {
            Some(wt) => wt.branch.clone().unwrap_or_else(|| "detached".to_string()),
            None => {
                if self.snapshot.current_branch.is_empty() {
                    "HEAD".to_string()
                } else {
                    self.snapshot.current_branch.clone()
                }
            }
        };

        let wt_file_count = match (&active_wt, &self.worktree_tree_state) {
            (None, _) => Some(self.snapshot.working_tree.files.len()),
            (Some(wt), WorktreeTreeState::Ready(tree))
                if self.worktree_tree_for.as_deref() == Some(wt.as_str()) =>
            {
                Some(tree.files.len())
            }
            (Some(_), _) => active_wt_info.as_ref().map(|w| w.dirty_files),
        };
        let working_tab_label = match wt_file_count {
            Some(count) => format!("Working Tree ({count})"),
            None => "Working Tree".to_string(),
        };
        let branch_tab_label = match &self.branch_diff_state {
            BranchDiffState::Ready(diff)
                if self
                    .branch_diff_key
                    .as_ref()
                    .is_some_and(|(wt, _)| wt == &active_wt) =>
            {
                format!("vs {} ({})", diff.base_ref, diff.files.len())
            }
            _ => "Branch Diff".to_string(),
        };

        let body: AnyElement = match self.inspector_tab {
            ChangesInspectorTab::WorkingTree => {
                self.render_working_tree_tab_body(active_wt.clone(), cx)
            }
            ChangesInspectorTab::BranchNet => {
                self.render_branch_net_tab_body(active_wt.clone(), cx)
            }
        };

        div()
            .id("canvas-working-files-inspector")
            .absolute()
            .bottom(px(14.0))
            .left(px(14.0))
            .w(px(416.0))
            .max_h(px(480.0))
            .floating_surface(cx)
            .flex()
            .flex_col()
            .overflow_hidden()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_scroll_wheel(|_, _, cx| cx.stop_propagation())
            // Header: active worktree/root context + quick actions
            .child(
                div()
                    .px(px(12.0))
                    .py(px(8.0))
                    .border_b_1()
                    .border_color(palette.border_hair)
                    .bg(palette.bg_inset)
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .min_w_0()
                            .child(
                                mergeon_ui::icon(if active_wt.is_some() {
                                    Lucide::FolderTree
                                } else {
                                    Lucide::FolderGit2
                                })
                                .size(px(13.0))
                                .tone(if active_wt.is_some() {
                                    IconTone::Active
                                } else {
                                    IconTone::Muted
                                }),
                            )
                            .child(
                                div()
                                    .truncate()
                                    .text_size(text::UI)
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(palette.text_1)
                                    .child(wt_title),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_shrink_0()
                                    .items_center()
                                    .gap(px(3.0))
                                    .px(px(6.0))
                                    .py(px(1.5))
                                    .rounded(Radius::Sm.px(cx))
                                    .bg(palette.primary_soft)
                                    .border_1()
                                    .border_color(palette.primary_soft_border)
                                    .text_size(text::MICRO)
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(palette.primary_soft_foreground)
                                    .child(
                                        mergeon_ui::icon(Lucide::GitBranch)
                                            .size(px(10.0))
                                            .tone(IconTone::Current),
                                    )
                                    .child(active_branch),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_shrink_0()
                            .items_center()
                            .gap(px(2.0))
                            .when_some(
                                active_wt_info
                                    .as_ref()
                                    .and_then(|w| w.head_hash.clone())
                                    .filter(|h| !h.is_empty()),
                                |el, head_hash| {
                                    el.child(
                                        mergeon_ui::button("wf-inspector-jump-commit")
                                            .ghost()
                                            .xs()
                                            .icon(Lucide::GitCommitHorizontal)
                                            .tooltip("Inspect worktree HEAD commit")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                cx.stop_propagation();
                                                this.select_commit(head_hash.clone(), cx);
                                            })),
                                    )
                                },
                            )
                            .when(active_wt.is_some(), |el| {
                                el.child(
                                    mergeon_ui::button("wf-inspector-back-root")
                                        .ghost()
                                        .xs()
                                        .label("Root")
                                        .tooltip("Switch back to main repository checkout")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            cx.stop_propagation();
                                            this.select_worktree_with_tab(None, None, cx);
                                        })),
                                )
                            })
                            .child(
                                mergeon_ui::button("wf-inspector-refresh")
                                    .ghost()
                                    .xs()
                                    .icon(Lucide::RefreshCw)
                                    .tooltip("Refresh changes")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        cx.stop_propagation();
                                        if this.selected_worktree.is_some() {
                                            this.load_selected_worktree_tree(true, cx);
                                        }
                                        if this.inspector_tab == ChangesInspectorTab::BranchNet {
                                            this.load_branch_net_diff(true, cx);
                                        } else {
                                            this.refresh(cx);
                                        }
                                    })),
                            )
                            .child(
                                mergeon_ui::button("wf-inspector-close")
                                    .ghost()
                                    .xs()
                                    .icon(Lucide::X)
                                    .tooltip("Close (Esc)")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.inspector = None;
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
            // Segmented 2-tab bar: Working Tree | Branch Diff
            .child(
                div()
                    .px(px(10.0))
                    .py(px(6.0))
                    .border_b_1()
                    .border_color(palette.border_hair)
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child({
                        let active = self.inspector_tab == ChangesInspectorTab::WorkingTree;
                        div()
                            .rounded(Radius::Md.px(cx))
                            .border_1()
                            .border_color(if active {
                                palette.primary_soft_border
                            } else {
                                transparent_black().into()
                            })
                            .bg(if active {
                                palette.primary_soft.into()
                            } else {
                                transparent_black()
                            })
                            .child(
                                mergeon_ui::button("wf-tab-working-tree")
                                    .ghost()
                                    .xs()
                                    .icon(Lucide::FileDiff)
                                    .label(working_tab_label)
                                    .selected(active)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.set_inspector_tab(
                                            ChangesInspectorTab::WorkingTree,
                                            cx,
                                        );
                                    })),
                            )
                    })
                    .child({
                        let active = self.inspector_tab == ChangesInspectorTab::BranchNet;
                        div()
                            .rounded(Radius::Md.px(cx))
                            .border_1()
                            .border_color(if active {
                                palette.primary_soft_border
                            } else {
                                transparent_black().into()
                            })
                            .bg(if active {
                                palette.primary_soft.into()
                            } else {
                                transparent_black()
                            })
                            .child(
                                mergeon_ui::button("wf-tab-branch-net")
                                    .ghost()
                                    .xs()
                                    .icon(Lucide::GitCompareArrows)
                                    .label(branch_tab_label)
                                    .selected(active)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.set_inspector_tab(ChangesInspectorTab::BranchNet, cx);
                                    })),
                            )
                    }),
            )
            .child(body)
            .into_any_element()
    }

    fn render_working_tree_tab_body(
        &self,
        active_wt: Option<String>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = *cx.palette();
        let files: &[WorkingFileEntry] = match &active_wt {
            None => &self.snapshot.working_tree.files,
            Some(wt_path) => {
                if self.worktree_tree_for.as_deref() != Some(wt_path.as_str()) {
                    return div()
                        .py(px(22.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .gap(px(8.0))
                        .text_size(text::CAPTION)
                        .text_color(palette.text_3)
                        .child(
                            mergeon_ui::spinner()
                                .size(SpinnerSize::Sm)
                                .color(SpinnerColor::Primary),
                        )
                        .child("Loading worktree changes…")
                        .into_any_element();
                }
                match &self.worktree_tree_state {
                    WorktreeTreeState::Idle | WorktreeTreeState::Loading => {
                        return div()
                            .py(px(22.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .gap(px(8.0))
                            .text_size(text::CAPTION)
                            .text_color(palette.text_3)
                            .child(
                                mergeon_ui::spinner()
                                    .size(SpinnerSize::Sm)
                                    .color(SpinnerColor::Primary),
                            )
                            .child("Loading worktree changes…")
                            .into_any_element();
                    }
                    WorktreeTreeState::Error(err) => {
                        return div()
                            .p(px(14.0))
                            .text_size(text::CAPTION)
                            .text_color(palette.destructive_foreground)
                            .child(format!("Could not read worktree: {err}"))
                            .into_any_element();
                    }
                    WorktreeTreeState::Ready(tree) => &tree.files,
                }
            }
        };

        if files.is_empty() {
            return div()
                .px(px(14.0))
                .py(px(20.0))
                .flex()
                .items_center()
                .justify_center()
                .text_size(text::CAPTION)
                .text_color(palette.text_3)
                .child("Working tree is clean.")
                .into_any_element();
        }

        let rows: Vec<AnyElement> = files
            .iter()
            .map(|entry| {
                let entry_clone = entry.clone();
                let wt_for_click = active_wt.clone();
                let (dir, name) = split_path(&entry.path);
                let is_open = self.diff_drawer.as_ref().is_some_and(|d| {
                    matches!(
                        &d.target,
                        ObserveDiffTarget::WorkingTree { path, worktree, .. }
                        if path == &entry.path && worktree == &active_wt
                    )
                });
                div()
                    .id(SharedString::from(format!("wf-row-{}", entry.path)))
                    .px(px(8.0))
                    .py(px(5.0))
                    .rounded(Radius::Md.px(cx))
                    .bg(if is_open {
                        palette.primary_soft.into()
                    } else {
                        transparent_black()
                    })
                    .hover(|style| style.bg(palette.bg_hover))
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        let staged = entry_clone.staged && !entry_clone.unstaged;
                        this.open_working_file_diff_for(
                            &entry_clone,
                            staged,
                            wt_for_click.clone(),
                            cx,
                        );
                    }))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .min_w_0()
                            .child(mergeon_ui::status_badge(&entry.status))
                            .child(
                                div()
                                    .flex()
                                    .items_baseline()
                                    .gap(px(4.0))
                                    .min_w_0()
                                    .child(
                                        div()
                                            .text_size(text::UI)
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(palette.text_1)
                                            .child(name),
                                    )
                                    .when(!dir.is_empty(), |el| {
                                        el.child(
                                            div()
                                                .min_w_0()
                                                .truncate()
                                                .text_size(text::MICRO)
                                                .text_color(palette.text_3)
                                                .child(dir),
                                        )
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_shrink_0()
                            .items_center()
                            .gap(px(4.0))
                            .text_size(text::MICRO)
                            .font_weight(FontWeight::SEMIBOLD)
                            .when(entry.additions > 0, |el| {
                                el.child(
                                    div()
                                        .text_color(palette.diff_add_sign)
                                        .child(format!("+{}", entry.additions)),
                                )
                            })
                            .when(entry.deletions > 0, |el| {
                                el.child(
                                    div()
                                        .text_color(palette.diff_del_sign)
                                        .child(format!("-{}", entry.deletions)),
                                )
                            }),
                    )
                    .into_any_element()
            })
            .collect();

        div()
            .id("canvas-wf-list-scroll")
            .p(px(8.0))
            .max_h(px(360.0))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap(px(2.0))
            .children(rows)
            .into_any_element()
    }

    fn render_branch_net_tab_body(
        &self,
        active_wt: Option<String>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let palette = *cx.palette();
        let diff = match &self.branch_diff_state {
            BranchDiffState::Idle | BranchDiffState::Loading => {
                return div()
                    .py(px(24.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .gap(px(8.0))
                    .text_size(text::CAPTION)
                    .text_color(palette.text_3)
                    .child(
                        mergeon_ui::spinner()
                            .size(SpinnerSize::Sm)
                            .color(SpinnerColor::Primary),
                    )
                    .child("Computing net branch diff…")
                    .into_any_element();
            }
            BranchDiffState::Error(err) => {
                return div()
                    .p(px(14.0))
                    .text_size(text::CAPTION)
                    .text_color(palette.destructive_foreground)
                    .child(format!("Could not compute branch diff: {err}"))
                    .into_any_element();
            }
            BranchDiffState::Ready(diff) => diff,
        };

        let base_chips: Vec<AnyElement> = diff
            .available_bases
            .iter()
            .take(6)
            .map(|base| {
                let is_sel = diff.base_ref == *base;
                let base_click = base.clone();
                div()
                    .rounded(Radius::Sm.px(cx))
                    .border_1()
                    .border_color(if is_sel {
                        palette.primary_soft_border
                    } else {
                        palette.border_hair
                    })
                    .bg(if is_sel {
                        palette.primary_soft
                    } else {
                        palette.bg_inset
                    })
                    .child(
                        mergeon_ui::button(SharedString::from(format!("branch-diff-base-{base}")))
                            .ghost()
                            .xs()
                            .label(base.clone())
                            .selected(is_sel)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.set_branch_diff_base(base_click.clone(), cx);
                            })),
                    )
                    .into_any_element()
            })
            .collect();

        let summary_text = {
            let mut parts: Vec<String> = Vec::new();
            if diff.commits_ahead > 0 {
                parts.push(format!(
                    "{} {}",
                    diff.commits_ahead,
                    if diff.commits_ahead == 1 {
                        "commit"
                    } else {
                        "commits"
                    }
                ));
            }
            if diff.files.iter().any(|f| f.in_working_tree) {
                parts.push("working tree".to_string());
            }
            if parts.is_empty() {
                format!("Up to date with {}", diff.base_ref)
            } else {
                parts.join(" + ")
            }
        };

        let base_for_rows = diff.base_ref.clone();
        let total_files = diff.files.len();
        let visible_limit = self
            .branch_net_visible_limit
            .max(BRANCH_NET_VISIBLE_PAGE_SIZE);
        let hidden_count = total_files.saturating_sub(visible_limit);
        let shown_count = total_files.min(visible_limit);
        let rows: Vec<AnyElement> = diff
            .files
            .iter()
            .take(visible_limit)
            .map(|entry| {
                let entry_clone = entry.clone();
                let base_click = base_for_rows.clone();
                let wt_click = active_wt.clone();
                let (dir, name) = split_path(&entry.path);
                let is_open = self.diff_drawer.as_ref().is_some_and(|d| {
                    matches!(
                        &d.target,
                        ObserveDiffTarget::BranchNetFile {
                            base_ref,
                            path,
                            worktree,
                            ..
                        } if base_ref == &diff.base_ref
                            && path == &entry.path
                            && worktree == &active_wt
                    )
                });
                div()
                    .id(SharedString::from(format!("bn-row-{}", entry.path)))
                    .px(px(8.0))
                    .py(px(5.0))
                    .rounded(Radius::Md.px(cx))
                    .bg(if is_open {
                        palette.primary_soft.into()
                    } else {
                        transparent_black()
                    })
                    .hover(|style| style.bg(palette.bg_hover))
                    .cursor_pointer()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.open_branch_net_file_diff(
                            &base_click,
                            &entry_clone,
                            wt_click.clone(),
                            cx,
                        );
                    }))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .min_w_0()
                            .child(mergeon_ui::status_badge(&entry.status))
                            .child(
                                div()
                                    .flex()
                                    .items_baseline()
                                    .gap(px(4.0))
                                    .min_w_0()
                                    .child(
                                        div()
                                            .text_size(text::UI)
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(palette.text_1)
                                            .child(name),
                                    )
                                    .when(!dir.is_empty(), |el| {
                                        el.child(
                                            div()
                                                .min_w_0()
                                                .truncate()
                                                .text_size(text::MICRO)
                                                .text_color(palette.text_3)
                                                .child(dir),
                                        )
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_shrink_0()
                            .items_center()
                            .gap(px(5.0))
                            .when(entry.in_working_tree, |el| {
                                el.child(
                                    div()
                                        .px(px(4.5))
                                        .py(px(0.5))
                                        .rounded(Radius::Sm.px(cx))
                                        .bg(palette.warning_soft)
                                        .text_size(text::MICRO)
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(palette.warning_soft_foreground)
                                        .child("dirty"),
                                )
                            })
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(4.0))
                                    .text_size(text::MICRO)
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .when(entry.additions > 0, |el| {
                                        el.child(
                                            div()
                                                .text_color(palette.diff_add_sign)
                                                .child(format!("+{}", entry.additions)),
                                        )
                                    })
                                    .when(entry.deletions > 0, |el| {
                                        el.child(
                                            div()
                                                .text_color(palette.diff_del_sign)
                                                .child(format!("-{}", entry.deletions)),
                                        )
                                    }),
                            ),
                    )
                    .into_any_element()
            })
            .collect();

        div()
            .flex()
            .flex_col()
            .min_h_0()
            // Base picker + net summary header
            .child(
                div()
                    .px(px(10.0))
                    .py(px(7.0))
                    .border_b_1()
                    .border_color(palette.border_hair)
                    .flex()
                    .flex_col()
                    .gap(px(5.0))
                    .when(!base_chips.is_empty(), |el| {
                        el.child(
                            div()
                                .flex()
                                .items_center()
                                .flex_wrap()
                                .gap(px(4.0))
                                .child(
                                    div()
                                        .text_size(text::MICRO)
                                        .text_color(palette.text_3)
                                        .mr(px(2.0))
                                        .child("Base:"),
                                )
                                .children(base_chips),
                        )
                    })
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .text_size(text::MICRO)
                                    .text_color(palette.text_3)
                                    .child(summary_text),
                            )
                            .when(diff.total_additions > 0 || diff.total_deletions > 0, |el| {
                                el.child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(5.0))
                                        .text_size(text::MICRO)
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .when(diff.total_additions > 0, |s| {
                                            s.child(
                                                div()
                                                    .text_color(palette.diff_add_sign)
                                                    .child(format!("+{}", diff.total_additions)),
                                            )
                                        })
                                        .when(diff.total_deletions > 0, |s| {
                                            s.child(
                                                div()
                                                    .text_color(palette.diff_del_sign)
                                                    .child(format!("-{}", diff.total_deletions)),
                                            )
                                        }),
                                )
                            }),
                    ),
            )
            .child(if rows.is_empty() {
                div()
                    .px(px(14.0))
                    .py(px(20.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(text::CAPTION)
                    .text_color(palette.text_3)
                    .child(format!("No net changes vs {}.", diff.base_ref))
                    .into_any_element()
            } else {
                let next_batch = hidden_count.min(BRANCH_NET_VISIBLE_PAGE_SIZE);
                div()
                    .flex()
                    .flex_col()
                    .min_h_0()
                    .child(
                        div()
                            .id("canvas-branch-diff-scroll")
                            .p(px(8.0))
                            .max_h(px(300.0))
                            .overflow_y_scroll()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .children(rows),
                    )
                    .when(hidden_count > 0, |el| {
                        el.child(
                            div()
                                .px(px(10.0))
                                .py(px(6.0))
                                .border_t_1()
                                .border_color(palette.border_hair)
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap(px(8.0))
                                .child(
                                    div()
                                        .text_size(text::MICRO)
                                        .text_color(palette.text_3)
                                        .child(format!(
                                            "Showing {shown_count} of {total_files} files"
                                        )),
                                )
                                .child(
                                    mergeon_ui::button("branch-net-show-more")
                                        .outline()
                                        .xs()
                                        .label(format!("Show +{next_batch}"))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            cx.stop_propagation();
                                            this.branch_net_visible_limit = this
                                                .branch_net_visible_limit
                                                .saturating_add(BRANCH_NET_VISIBLE_PAGE_SIZE);
                                            cx.notify();
                                        })),
                                ),
                        )
                    })
                    .into_any_element()
            })
            .into_any_element()
    }

    // -----------------------------------------------------------------------
    // Read-Only Diff Spotlight (centered) & Smart Floating Dock (Esc to close)
    // -----------------------------------------------------------------------

    fn render_diff_drawer(&self, now: Instant, cx: &mut Context<Self>) -> Option<AnyElement> {
        let drawer = self.diff_drawer.as_ref()?;
        let palette = *cx.palette();
        let (dir, name) = split_path(&drawer.path);
        let toggle_label = view_toggle_label(self.diff_view_mode);
        let target_for_tab = drawer.target.clone();
        let is_staged_view = matches!(
            drawer.target,
            ObserveDiffTarget::WorkingTree { staged: true, .. }
        );
        let presentation = self.diff_presentation;
        let is_spotlight = presentation == DiffPresentation::Spotlight;
        let dock_bottom = presentation == DiffPresentation::Docked
            && self.orientation == CanvasOrientation::Horizontal;
        let live_badge_visible = drawer
            .last_live_refresh
            .is_some_and(|t| now.saturating_duration_since(t) < LIVE_DIFF_BADGE_DURATION);

        let siblings = self.diff_sibling_files();
        let sibling_count = siblings.len();
        let current_sibling_idx = siblings.iter().position(|f| f.path == drawer.path);
        // Show compact file list sidebar in Spotlight (and horizontal Bottom Dock) when 2+ files exist.
        let show_file_sidebar = sibling_count >= 2 && (is_spotlight || dock_bottom);

        let is_empty = self.diff_viewer.read(cx).is_empty();
        let whole_file_fell_back = drawer
            .payload
            .as_ref()
            .is_some_and(|p| p.whole_file_fell_back);
        let too_large = drawer
            .payload
            .as_ref()
            .filter(|p| p.too_large)
            .map(|p| p.size);

        let body = if drawer.loading {
            div()
                .flex()
                .flex_col()
                .size_full()
                .items_center()
                .justify_center()
                .gap(rems(0.5))
                .text_color(palette.muted_foreground)
                .child(mergeon_ui::spinner().color(SpinnerColor::Primary))
                .child("Loading diff…")
                .into_any_element()
        } else if let Some(err) = &drawer.error {
            div()
                .flex()
                .flex_col()
                .size_full()
                .items_center()
                .justify_center()
                .p(px(20.0))
                .gap(px(6.0))
                .text_color(palette.destructive_foreground)
                .child(
                    mergeon_ui::icon(Lucide::CircleAlert)
                        .size(px(20.0))
                        .tone(IconTone::Danger),
                )
                .child(err.clone())
                .into_any_element()
        } else if let Some(size) = too_large {
            div()
                .flex()
                .size_full()
                .items_center()
                .justify_center()
                .text_color(palette.muted_foreground)
                .child(format!(
                    "Diff too large to display here (over {})",
                    format_size(size as f64)
                ))
                .into_any_element()
        } else if is_empty {
            div()
                .flex()
                .size_full()
                .items_center()
                .justify_center()
                .text_color(palette.muted_foreground)
                .child("No changes to display")
                .into_any_element()
        } else {
            self.diff_viewer.clone().into_any_element()
        };

        let dock_label = if is_spotlight { "Dock" } else { "Spotlight" };
        let dock_tooltip = if is_spotlight {
            match self.orientation {
                CanvasOrientation::Horizontal => "Dock as floating bottom panel (D)",
                CanvasOrientation::Vertical => "Dock as floating side panel (D)",
            }
        } else {
            "Expand to centered Diff Spotlight (D)"
        };

        let file_sidebar = show_file_sidebar.then(|| {
            let active_path = drawer.path.clone();
            div()
                .id("diff-spotlight-files")
                .flex()
                .flex_col()
                .flex_none()
                .w(px(if is_spotlight { 232.0 } else { 208.0 }))
                .h_full()
                .min_h_0()
                .border_r_1()
                .border_color(palette.border)
                .bg(palette.bg_inset)
                .overflow_hidden()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .flex_none()
                        .px(px(10.0))
                        .py(px(7.0))
                        .border_b_1()
                        .border_color(palette.border)
                        .text_size(text::MICRO)
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(palette.text_3)
                        .child(format!("Files ({sibling_count})"))
                        .child("↑/↓"),
                )
                .child(
                    div()
                        .id("diff-spotlight-files-scroll")
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_h_0()
                        .overflow_y_scroll()
                        .p(px(6.0))
                        .gap(px(2.0))
                        .children(siblings.iter().enumerate().map(|(idx, item)| {
                            let is_active = item.path == active_path;
                            let (item_dir, item_name) = split_path(&item.path);
                            let tooltip_path = item.path.clone();
                            div()
                                .id(("diff-sibling", idx))
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap(px(6.0))
                                .px(px(7.0))
                                .py(px(5.0))
                                .rounded(Radius::Sm.px(cx))
                                .cursor_pointer()
                                .tooltip(mergeon_ui::tooltip(tooltip_path))
                                .when(is_active, |row| {
                                    row.bg(palette.sidebar_row_selected)
                                        .text_color(palette.text_1)
                                })
                                .when(!is_active, |row| {
                                    row.text_color(palette.text_2)
                                        .hover(move |s| s.bg(palette.sidebar_row_hover))
                                })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.open_diff_sibling(idx, cx);
                                }))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(6.0))
                                        .min_w_0()
                                        .flex_1()
                                        .child(mergeon_ui::status_badge(&item.status))
                                        .child(
                                            div()
                                                .flex()
                                                .flex_col()
                                                .min_w_0()
                                                .flex_1()
                                                .child(
                                                    div()
                                                        .text_size(text::CAPTION)
                                                        .font_weight(if is_active {
                                                            FontWeight::SEMIBOLD
                                                        } else {
                                                            FontWeight::MEDIUM
                                                        })
                                                        .truncate()
                                                        .child(item_name),
                                                )
                                                .when(!item_dir.is_empty(), |col| {
                                                    col.child(
                                                        div()
                                                            .text_size(text::MICRO)
                                                            .text_color(palette.text_3)
                                                            .truncate()
                                                            .child(item_dir),
                                                    )
                                                }),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_shrink_0()
                                        .items_center()
                                        .gap(px(3.0))
                                        .text_size(text::MICRO)
                                        .font_weight(FontWeight::MEDIUM)
                                        .when(item.additions > 0, |el| {
                                            el.child(
                                                div()
                                                    .text_color(palette.diff_add_sign)
                                                    .child(format!("+{}", item.additions)),
                                            )
                                        })
                                        .when(item.deletions > 0, |el| {
                                            el.child(
                                                div()
                                                    .text_color(palette.diff_del_sign)
                                                    .child(format!("-{}", item.deletions)),
                                            )
                                        }),
                                )
                        })),
                )
        });

        let card = div()
            .id("canvas-diff-drawer")
            .bg(palette.card)
            .border_1()
            .border_color(palette.floating_border)
            .rounded(Radius::Xl.px(cx))
            .shadow(floating_shadow(cx))
            .flex()
            .flex_col()
            .overflow_hidden()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_scroll_wheel(|_, _, cx| cx.stop_propagation())
            // Strictly read-only Header
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_none()
                    .border_b_1()
                    .border_color(palette.border)
                    .bg(palette.bg_inset)
                    .px(px(14.0))
                    .py(px(9.0))
                    .gap(px(6.0))
                    // Top row: file path + status + stats + live badge + prev/next + dock + close
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(8.0))
                            .min_w_0()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(7.0))
                                    .min_w_0()
                                    .child(mergeon_ui::status_badge(&drawer.status))
                                    .child(
                                        div()
                                            .id("drawer-file-path")
                                            .flex()
                                            .items_baseline()
                                            .min_w_0()
                                            .overflow_hidden()
                                            .whitespace_nowrap()
                                            .tooltip(mergeon_ui::tooltip(drawer.path.clone()))
                                            .when(!dir.is_empty(), |el| {
                                                el.child(
                                                    div()
                                                        .text_size(text::CAPTION)
                                                        .text_color(palette.text_3)
                                                        .child(dir),
                                                )
                                            })
                                            .child(
                                                div()
                                                    .text_size(text::BODY)
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(palette.text_1)
                                                    .child(name),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_shrink_0()
                                            .items_center()
                                            .gap(px(4.0))
                                            .text_size(text::CAPTION)
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .when(drawer.additions > 0, |el| {
                                                el.child(
                                                    div()
                                                        .text_color(palette.diff_add_sign)
                                                        .child(format!("+{}", drawer.additions)),
                                                )
                                            })
                                            .when(drawer.deletions > 0, |el| {
                                                el.child(
                                                    div()
                                                        .text_color(palette.diff_del_sign)
                                                        .child(format!("-{}", drawer.deletions)),
                                                )
                                            }),
                                    )
                                    .when(live_badge_visible, |el| {
                                        el.child(
                                            div()
                                                .flex()
                                                .flex_shrink_0()
                                                .items_center()
                                                .gap(px(4.0))
                                                .px(px(6.0))
                                                .py(px(1.5))
                                                .rounded_full()
                                                .bg(with_alpha(palette.success, 0.14))
                                                .text_size(text::MICRO)
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(palette.success)
                                                .child(
                                                    div()
                                                        .w(px(5.0))
                                                        .h(px(5.0))
                                                        .rounded_full()
                                                        .bg(palette.success),
                                                )
                                                .child("Live updated"),
                                        )
                                    }),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_shrink_0()
                                    .items_center()
                                    .gap(px(4.0))
                                    .when(sibling_count >= 2, |el| {
                                        let pos_label = current_sibling_idx
                                            .map(|i| format!("{}/{sibling_count}", i + 1))
                                            .unwrap_or_else(|| format!("–/{sibling_count}"));
                                        el.child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .gap(px(2.0))
                                                .child(
                                                    mergeon_ui::button("drawer-prev-file")
                                                        .ghost()
                                                        .xs()
                                                        .icon(Lucide::ChevronUp)
                                                        .tooltip("Previous file (↑ / K)")
                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                            cx.stop_propagation();
                                                            this.step_diff_sibling(-1, cx);
                                                        })),
                                                )
                                                .child(
                                                    div()
                                                        .text_size(text::MICRO)
                                                        .text_color(palette.text_3)
                                                        .px(px(2.0))
                                                        .child(pos_label),
                                                )
                                                .child(
                                                    mergeon_ui::button("drawer-next-file")
                                                        .ghost()
                                                        .xs()
                                                        .icon(Lucide::ChevronDown)
                                                        .tooltip("Next file (↓ / J)")
                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                            cx.stop_propagation();
                                                            this.step_diff_sibling(1, cx);
                                                        })),
                                                ),
                                        )
                                    })
                                    .child(
                                        mergeon_ui::button("drawer-toggle-dock")
                                            .outline()
                                            .xs()
                                            .icon(Lucide::PanelLeft)
                                            .label(dock_label)
                                            .tooltip(dock_tooltip)
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                cx.stop_propagation();
                                                this.toggle_diff_presentation(cx);
                                            })),
                                    )
                                    .child(
                                        mergeon_ui::button("drawer-close")
                                            .ghost()
                                            .xs()
                                            .icon(Lucide::X)
                                            .tooltip("Close diff (Esc)")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                cx.stop_propagation();
                                                this.diff_drawer = None;
                                                cx.notify();
                                            })),
                                    ),
                            ),
                    )
                    // Bottom row: context label + read-only viewer toggles
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .justify_between()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.0))
                                    .child(
                                        div()
                                            .text_size(text::MICRO)
                                            .text_color(palette.text_3)
                                            .child(drawer.subtitle.clone()),
                                    )
                                    .when(drawer.both_sides, |el| {
                                        el.child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .gap(px(2.0))
                                                .child(
                                                    mergeon_ui::button("drawer-side-unstaged")
                                                        .ghost()
                                                        .xs()
                                                        .label("Unstaged")
                                                        .selected(!is_staged_view)
                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                            cx.stop_propagation();
                                                            this.switch_drawer_working_side(
                                                                false, cx,
                                                            );
                                                        })),
                                                )
                                                .child(
                                                    mergeon_ui::button("drawer-side-staged")
                                                        .ghost()
                                                        .xs()
                                                        .label("Staged")
                                                        .selected(is_staged_view)
                                                        .on_click(cx.listener(|this, _, _, cx| {
                                                            cx.stop_propagation();
                                                            this.switch_drawer_working_side(
                                                                true, cx,
                                                            );
                                                        })),
                                                ),
                                        )
                                    }),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(4.0))
                                    .child(
                                        mergeon_ui::button("drawer-toggle-view")
                                            .ghost()
                                            .xs()
                                            .label(toggle_label)
                                            .tooltip(format!("Switch to {toggle_label} view"))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                cx.stop_propagation();
                                                this.diff_view_mode = match this.diff_view_mode {
                                                    DiffViewMode::Unified => DiffViewMode::Split,
                                                    DiffViewMode::Split => DiffViewMode::Unified,
                                                };
                                                let mode = this.diff_view_mode;
                                                this.diff_viewer.update(cx, |v, cx| {
                                                    v.set_view_mode(mode, cx);
                                                });
                                                cx.notify();
                                            })),
                                    )
                                    .child(
                                        mergeon_ui::button("drawer-toggle-ws")
                                            .ghost()
                                            .xs()
                                            .label("Ignore spaces")
                                            .selected(self.ignore_whitespace)
                                            .tooltip(ignore_whitespace_tooltip(
                                                self.ignore_whitespace,
                                            ))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                cx.stop_propagation();
                                                this.ignore_whitespace = !this.ignore_whitespace;
                                                this.reload_diff_drawer(cx);
                                            })),
                                    )
                                    .child(
                                        mergeon_ui::button("drawer-toggle-whole")
                                            .ghost()
                                            .xs()
                                            .label("Whole file")
                                            .selected(self.whole_file)
                                            .tooltip(whole_file_tooltip(self.whole_file))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                cx.stop_propagation();
                                                this.whole_file = !this.whole_file;
                                                this.reload_diff_drawer(cx);
                                            })),
                                    )
                                    .when(
                                        self.allow_open_in_tab
                                            && matches!(
                                                &target_for_tab,
                                                ObserveDiffTarget::WorkingTree {
                                                    worktree: None,
                                                    ..
                                                } | ObserveDiffTarget::CommitFile { .. }
                                            ),
                                        |el| {
                                            el.child(
                                                mergeon_ui::button("drawer-open-tab")
                                                    .outline()
                                                    .xs()
                                                    .icon(Lucide::ExternalLink)
                                                    .label("Open in tab")
                                                    .tooltip(
                                                        "Open this file diff in a workspace tab",
                                                    )
                                                    .on_click(cx.listener(move |_, _, _, cx| {
                                                        cx.stop_propagation();
                                                        cx.emit(CanvasViewEvent::OpenInTab(
                                                            target_for_tab.clone(),
                                                        ));
                                                    })),
                                            )
                                        },
                                    ),
                            ),
                    ),
            )
            // Body: optional compact sibling file list + DiffViewer
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .overflow_hidden()
                    .children(file_sidebar)
                    .child(div().flex().flex_1().min_h_0().min_w_0().child(body)),
            )
            .when(whole_file_fell_back, |el| {
                el.child(
                    div()
                        .flex_none()
                        .px(px(14.0))
                        .py(px(6.0))
                        .border_t_1()
                        .border_color(palette.border)
                        .text_size(text::MICRO)
                        .text_color(palette.muted_foreground)
                        .child("File too large for Whole file — showing changes only."),
                )
            });

        if is_spotlight {
            Some(
                div()
                    .id("canvas-diff-spotlight-backdrop")
                    .absolute()
                    .inset_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .p(px(28.0))
                    .bg(with_alpha(palette.background, 0.56))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            cx.stop_propagation();
                            this.diff_drawer = None;
                            cx.notify();
                        }),
                    )
                    .on_scroll_wheel(|_, _, cx| cx.stop_propagation())
                    .child(
                        card.w(relative(0.86))
                            .h(relative(0.84))
                            .min_w(px(560.0))
                            .max_w(px(1240.0))
                            .max_h(px(860.0)),
                    )
                    .into_any_element(),
            )
        } else if dock_bottom {
            // Horizontal Canvas -> Smart floating bottom sheet leaving commit timeline + Working Tree visible above
            Some(
                card.absolute()
                    .left(px(14.0))
                    .right(px(14.0))
                    .bottom(px(14.0))
                    .h(relative(0.45))
                    .min_h(px(250.0))
                    .max_h(px(520.0))
                    .into_any_element(),
            )
        } else {
            // Vertical Canvas -> Smart floating right card tucked cleanly below the top-right HUD
            Some(
                card.absolute()
                    .top(px(64.0))
                    .right(px(14.0))
                    .bottom(px(14.0))
                    .w(relative(0.46))
                    .min_w(px(400.0))
                    .max_w(px(820.0))
                    .into_any_element(),
            )
        }
    }
}

impl Render for CanvasView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = *cx.palette();
        let now = Instant::now();

        if !self.has_framed_initial && self.has_loaded_snapshot {
            self.try_initial_frame();
        }

        let dt = self
            .last_frame_at
            .map_or(1.0 / 60.0, |prev| now.duration_since(prev).as_secs_f32());
        let camera_animating = if self.animator.reduced_motion {
            self.camera.snap_to_target();
            false
        } else {
            self.camera.step(dt)
        };
        self.animator.prune(now);
        let anim_active = self.animator.has_active(now);

        let needs_initial_measure =
            !self.has_framed_initial && self.has_loaded_snapshot && self.initial_frame_retries < 2;
        if needs_initial_measure {
            self.initial_frame_retries += 1;
        }

        let live_badge_active = self.diff_drawer.as_ref().is_some_and(|d| {
            d.last_live_refresh
                .is_some_and(|t| now.saturating_duration_since(t) < LIVE_DIFF_BADGE_DURATION)
        });
        if anim_active || camera_animating || needs_initial_measure || live_badge_active {
            self.last_frame_at = Some(now);
            window.request_animation_frame();
        } else {
            self.last_frame_at = None;
        }

        let vector_layer = self.render_vector_canvas(now, cx);
        let world_cards = self.render_world_cards(now, cx);
        let hud_left = self.render_top_left_hud(cx);
        let filter_popover = self.render_filter_popover(cx);
        let worktree_popover = self.render_worktree_popover(cx);
        let hud_right = self.render_top_right_hud(cx);
        let inspector = self.render_inspector(cx);
        let diff_drawer = self.render_diff_drawer(now, cx);

        let empty_or_error = if let Some(err) = &self.load_error {
            Some(
                div()
                    .absolute()
                    .bottom(px(18.0))
                    .right(px(18.0))
                    .floating_surface(cx)
                    .px(px(12.0))
                    .py(px(8.0))
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .text_size(text::CAPTION)
                    .text_color(palette.destructive_foreground)
                    .child(
                        mergeon_ui::icon(Lucide::TriangleAlert)
                            .size(px(14.0))
                            .tone(IconTone::Danger),
                    )
                    .child(err.clone())
                    .into_any_element(),
            )
        } else if !self.has_loaded_snapshot {
            Some(
                div()
                    .absolute()
                    .inset_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .gap(px(8.0))
                    .text_size(text::BODY)
                    .text_color(palette.text_3)
                    .child(mergeon_ui::spinner().color(SpinnerColor::Primary))
                    .child("Observing repository…")
                    .into_any_element(),
            )
        } else {
            None
        };

        div()
            .id("mergeon-live-canvas")
            .track_focus(&self.focus_handle)
            .relative()
            .size_full()
            .overflow_hidden()
            .bg(palette.background)
            .on_key_down(cx.listener(Self::handle_key_down))
            // Interactive Canvas Surface (pan + cursor-anchored wheel zoom)
            .child(
                div()
                    .id("live-canvas-viewport")
                    .relative()
                    .size_full()
                    .overflow_hidden()
                    .when(
                        matches!(self.drag_target, Some(CanvasDragTarget::Pan)) && self.drag_moved,
                        |el| el.cursor_grabbing(),
                    )
                    .when(
                        !(matches!(self.drag_target, Some(CanvasDragTarget::Pan))
                            && self.drag_moved),
                        |el| el.cursor_grab(),
                    )
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, event: &MouseDownEvent, window, cx| {
                            this.start_drag(CanvasDragTarget::Pan, event.position, window, cx);
                        }),
                    )
                    .on_scroll_wheel(cx.listener(|this, event: &ScrollWheelEvent, window, cx| {
                        let bounds = this.viewport_bounds.get();
                        let local = (
                            f32::from(event.position.x - bounds.origin.x),
                            f32::from(event.position.y - bounds.origin.y),
                        );
                        let delta = event.delta.pixel_delta(window.line_height());
                        let dy = f32::from(delta.y);
                        if dy.abs() > 0.01 {
                            let factor = (1.0 + dy * 0.0022).clamp(0.75, 1.35);
                            this.camera.zoom_at(local, factor);
                            if this.animator.reduced_motion {
                                this.camera.snap_to_target();
                            }
                            cx.stop_propagation();
                            cx.notify();
                        }
                    }))
                    .child(vector_layer)
                    .children(world_cards),
            )
            // Floating HUD & overlays (outside viewport scroll/drag container)
            .child(hud_left)
            .children(filter_popover)
            .children(worktree_popover)
            .child(hud_right)
            .children(inspector)
            .children(empty_or_error)
            .children(diff_drawer)
    }
}

fn delta_kind_color(kind: FileDeltaKind, palette: &mergeon_ui::Palette) -> Hsla {
    match kind {
        FileDeltaKind::Added => palette.success.into(),
        FileDeltaKind::Modified => palette.primary.into(),
        FileDeltaKind::Deleted => palette.destructive.into(),
        FileDeltaKind::RemovedFromDirty => palette.muted_foreground.into(),
    }
}

fn proportional_bar_fractions(additions: f32, deletions: f32) -> (f32, f32) {
    let add = additions.max(0.0);
    let del = deletions.max(0.0);
    let total = add + del;
    if total <= 0.0001 {
        (0.0, 0.0)
    } else {
        (add / total, del / total)
    }
}

fn cycle_sibling_index(current: Option<usize>, len: usize, delta: isize) -> Option<usize> {
    if len == 0 {
        return None;
    }
    let current = current.unwrap_or(0) as isize;
    let next = (current + delta).rem_euclid(len as isize) as usize;
    Some(next)
}

fn render_diff_bar(
    add_frac: f32,
    del_frac: f32,
    palette: &mergeon_ui::Palette,
    height_px: f32,
) -> impl IntoElement {
    let has_changes = add_frac > 0.0 || del_frac > 0.0;
    div()
        .w_full()
        .h(px(height_px))
        .rounded_full()
        .overflow_hidden()
        .bg(palette.bg_sunken)
        .flex()
        .when(has_changes, |bar| {
            bar.when(add_frac > 0.0, |b| {
                b.child(
                    div()
                        .h_full()
                        .w(relative(add_frac))
                        .bg(palette.diff_add_sign),
                )
            })
            .when(del_frac > 0.0, |b| {
                b.child(
                    div()
                        .h_full()
                        .w(relative(del_frac))
                        .bg(palette.diff_del_sign),
                )
            })
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diff_presentation_toggles_between_spotlight_and_docked() {
        assert_eq!(DiffPresentation::default(), DiffPresentation::Spotlight);
        assert_eq!(
            DiffPresentation::Spotlight.toggle(),
            DiffPresentation::Docked
        );
        assert_eq!(
            DiffPresentation::Docked.toggle(),
            DiffPresentation::Spotlight
        );
    }

    #[test]
    fn cycle_sibling_index_wraps_in_both_directions() {
        assert_eq!(cycle_sibling_index(None, 0, 1), None);
        assert_eq!(cycle_sibling_index(Some(0), 3, 1), Some(1));
        assert_eq!(cycle_sibling_index(Some(2), 3, 1), Some(0));
        assert_eq!(cycle_sibling_index(Some(0), 3, -1), Some(2));
        assert_eq!(cycle_sibling_index(None, 3, -1), Some(2));
    }

    // -----------------------------------------------------------------------
    // Real GPUI Interactive Tests (drag/release, clicks, filters, Zen mode)
    // -----------------------------------------------------------------------

    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{
        AnyWindowHandle, Modifiers, PlatformInput, TestAppContext, WindowBounds, WindowOptions,
    };
    use mergeon_git_query::{BranchesOverview, Commit};
    use mergeon_observe::{ObservedWorktree, WorkingTreeSnapshot};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct StaticObserveSource {
        snapshot: ObserveSnapshot,
    }

    impl ObserveSource for StaticObserveSource {
        fn source_kind(&self) -> ObserveSourceKind {
            ObserveSourceKind::Local
        }

        fn snapshot(&self, _commit_limit: u32) -> anyhow::Result<ObserveSnapshot> {
            Ok(self.snapshot.clone())
        }

        fn commit_files(&self, _commit_hash: &str) -> anyhow::Result<Vec<FileChange>> {
            Ok(vec![FileChange {
                path: "src/canvas.rs".into(),
                status: "M".into(),
                additions: 12,
                deletions: 4,
            }])
        }

        fn file_diff(
            &self,
            target: &ObserveDiffTarget,
            _options: &DiffOptions,
        ) -> anyhow::Result<DiffPayload> {
            let label = match target {
                ObserveDiffTarget::WorkingTree { path, worktree, .. } => {
                    format!("working:{}:{}", worktree.as_deref().unwrap_or("root"), path)
                }
                ObserveDiffTarget::BranchNetFile {
                    base_ref,
                    path,
                    worktree,
                    ..
                } => format!(
                    "branch-net:{}:{}:{}",
                    worktree.as_deref().unwrap_or("root"),
                    base_ref,
                    path
                ),
                ObserveDiffTarget::CommitFile { commit_hash, path } => {
                    format!("commit:{commit_hash}:{path}")
                }
            };
            Ok(DiffPayload {
                diff: format!("@@ -1,1 +1,2 @@\n-old\n+new ({label})\n+line\n"),
                ..Default::default()
            })
        }

        fn worktree_working_tree(&self, worktree: &str) -> anyhow::Result<WorkingTreeSnapshot> {
            if worktree == "/tmp/mergeon-agent-wt" {
                return Ok(WorkingTreeSnapshot {
                    files: vec![
                        test_file("src/agent_runner.rs", 28, 3),
                        test_file("src/auth.rs", 12, 2),
                    ],
                    total_additions: 40,
                    total_deletions: 5,
                    staged_count: 0,
                    unstaged_count: 2,
                });
            }
            Ok(self.snapshot.working_tree.clone())
        }

        fn branch_net_diff(
            &self,
            base_ref: Option<&str>,
            worktree: Option<&str>,
        ) -> anyhow::Result<NetBranchDiff> {
            let base = base_ref.unwrap_or("main").to_string();
            let current_branch = if worktree == Some("/tmp/mergeon-agent-wt") {
                "feature/wt-agent".to_string()
            } else {
                self.snapshot.current_branch.clone()
            };
            Ok(NetBranchDiff {
                base_ref: base.clone(),
                current_branch,
                merge_base: Some("main1".to_string()),
                commits_ahead: if worktree.is_some() { 2 } else { 3 },
                available_bases: vec!["main".into(), "develop".into(), "origin/main".into()],
                files: vec![
                    NetBranchFileChange {
                        path: "src/agent_runner.rs".into(),
                        status: "A".into(),
                        additions: 48,
                        deletions: 0,
                        in_working_tree: true,
                        untracked: false,
                    },
                    NetBranchFileChange {
                        path: "src/auth.rs".into(),
                        status: "M".into(),
                        additions: 14,
                        deletions: 4,
                        in_working_tree: false,
                        untracked: false,
                    },
                ],
                total_additions: 62,
                total_deletions: 4,
            })
        }
    }

    fn test_commit(hash: &str, message: &str, refs: &str, parents: &str) -> Commit {
        Commit {
            hash: hash.chars().take(7).collect(),
            full_hash: hash.to_string(),
            message: message.to_string(),
            author: "Spilveru".to_string(),
            email: "dev@example.com".to_string(),
            date: "2026-11-30T10:00:00Z".to_string(),
            body: String::new(),
            refs: refs.to_string(),
            parents: parents.to_string(),
        }
    }

    fn test_file(path: &str, add: u64, del: u64) -> WorkingFileEntry {
        WorkingFileEntry {
            path: path.to_string(),
            status: "M".to_string(),
            staged: false,
            unstaged: true,
            untracked: false,
            additions: add,
            deletions: del,
            staged_additions: 0,
            staged_deletions: 0,
            unstaged_additions: add,
            unstaged_deletions: del,
        }
    }

    fn sample_rich_snapshot() -> ObserveSnapshot {
        ObserveSnapshot {
            repo_name: "mergeon".into(),
            repo_path: "/tmp/mergeon".into(),
            current_branch: "feature/live".into(),
            head_hash: Some("feat2".into()),
            branches: BranchesOverview {
                current: "feature/live".into(),
                all: vec![
                    "feature/live".into(),
                    "main".into(),
                    "feature/wt-agent".into(),
                    "feature/old-experiment".into(),
                ],
                ..Default::default()
            },
            commits: vec![
                test_commit(
                    "rem01",
                    "remote-only stale",
                    "refs/remotes/origin/stale",
                    "root0",
                ),
                test_commit(
                    "wt001",
                    "worktree branch tip",
                    "refs/heads/feature/wt-agent",
                    "main1",
                ),
                test_commit(
                    "feat2",
                    "HEAD feature commit 2",
                    "HEAD -> refs/heads/feature/live",
                    "feat1",
                ),
                test_commit("feat1", "HEAD feature commit 1", "", "main1"),
                test_commit("main1", "main base tip", "refs/heads/main", "main0"),
                test_commit(
                    "old01",
                    "old experiment from main0",
                    "refs/heads/feature/old-experiment",
                    "main0",
                ),
                test_commit("main0", "main older", "", "root0"),
                test_commit("root0", "initial root", "", ""),
            ],
            working_tree: WorkingTreeSnapshot {
                files: vec![
                    test_file("src/a.rs", 20, 4),
                    test_file("src/b.rs", 10, 2),
                    test_file("docs/readme.md", 5, 0),
                ],
                total_additions: 35,
                total_deletions: 6,
                staged_count: 0,
                unstaged_count: 3,
            },
            worktrees: vec![
                ObservedWorktree {
                    name: "mergeon".into(),
                    path: "/tmp/mergeon".into(),
                    branch: Some("feature/live".into()),
                    head_hash: Some("feat2".into()),
                    is_main: true,
                    is_current: true,
                    dirty_files: 3,
                    additions: 35,
                    deletions: 6,
                },
                ObservedWorktree {
                    name: "mergeon-agent-wt".into(),
                    path: "/tmp/mergeon-agent-wt".into(),
                    branch: Some("feature/wt-agent".into()),
                    head_hash: Some("wt001".into()),
                    is_main: false,
                    is_current: false,
                    dirty_files: 2,
                    additions: 40,
                    deletions: 5,
                },
            ],
            timestamp_ms: 1000,
            agents: Vec::new(),
        }
    }

    fn mount_canvas(cx: &mut TestAppContext) -> (AnyWindowHandle, Entity<CanvasView>) {
        mount_canvas_with_snapshot(sample_rich_snapshot(), cx)
    }

    fn mount_canvas_with_snapshot(
        snapshot: ObserveSnapshot,
        cx: &mut TestAppContext,
    ) -> (AnyWindowHandle, Entity<CanvasView>) {
        cx.executor().allow_parking();
        cx.update(mergeon_ui::init);
        let source = Arc::new(StaticObserveSource { snapshot });
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                point(px(0.0), px(0.0)),
                size(px(1280.0), px(800.0)),
            ))),
            ..Default::default()
        };
        let (window, view) = cx.update(|cx| {
            gpui_kit::open_window(options, cx, |window, cx| {
                cx.new(|cx| {
                    CanvasView::new(source, ObserveConnectionState::Local, true, window, cx)
                })
            })
            .expect("test canvas window")
        });
        cx.run_until_parked();
        // Render two frames so initial viewport measurement and camera framing settle.
        for _ in 0..2 {
            cx.update_window(window, |_, window, cx| window.render_frame(cx))
                .expect("render frame");
            cx.run_until_parked();
        }
        (window, view)
    }

    fn mouse_down(pos: Point<Pixels>) -> PlatformInput {
        PlatformInput::MouseDown(MouseDownEvent {
            button: MouseButton::Left,
            position: pos,
            modifiers: Modifiers::default(),
            click_count: 1,
            first_mouse: false,
        })
    }

    fn mouse_move(pos: Point<Pixels>, pressed_button: Option<MouseButton>) -> PlatformInput {
        PlatformInput::MouseMove(MouseMoveEvent {
            position: pos,
            pressed_button,
            modifiers: Modifiers::default(),
        })
    }

    fn mouse_up(pos: Point<Pixels>) -> PlatformInput {
        PlatformInput::MouseUp(MouseUpEvent {
            button: MouseButton::Left,
            position: pos,
            modifiers: Modifiers::default(),
            click_count: 1,
        })
    }

    fn screen_center_of_rect(view: &CanvasView, rect: CanvasRect) -> Point<Pixels> {
        let bounds = view.viewport_bounds.get();
        let (sx, sy) = view.camera.world_to_screen(rect.center());
        point(bounds.origin.x + px(sx), bounds.origin.y + px(sy))
    }

    #[gpui_kit::test]
    async fn dragging_commit_card_moves_it_releases_on_mouseup_and_tidy_resets(
        cx: &mut TestAppContext,
    ) {
        let (window, view) = mount_canvas(cx);

        let start = view.read_with(cx, |v, _| {
            let commit = v
                .scene
                .commit_by_hash("feat2")
                .expect("HEAD commit card must be in scene");
            screen_center_of_rect(v, commit.card_rect)
        });
        let mid = point(start.x + px(84.0), start.y + px(36.0));
        let after = point(mid.x + px(140.0), mid.y + px(70.0));

        // 1. Drag commit card and release directly over the moved card.
        cx.update_window(window, |_, window, cx| {
            let _ = window.dispatch_event(mouse_down(start), cx);
            window.render_frame(cx);
            let _ = window.dispatch_event(mouse_move(mid, Some(MouseButton::Left)), cx);
            window.render_frame(cx);
            let _ = window.dispatch_event(mouse_up(mid), cx);
            window.render_frame(cx);
        })
        .unwrap();
        cx.run_until_parked();

        let (offset_after_drop, drag_active, inspector_open) = view.read_with(cx, |v, _| {
            (
                v.manual_offsets.commits.get("feat2").copied(),
                v.drag_target.is_some(),
                v.inspector.is_some(),
            )
        });
        assert!(
            offset_after_drop.is_some_and(|(dx, dy)| dx.abs() > 50.0 && dy.abs() > 20.0),
            "expected commit card offset to reflect drag, got {offset_after_drop:?}"
        );
        assert!(
            !drag_active,
            "drag_target must be cleared on MouseUp over card (never stick!)"
        );
        assert!(
            !inspector_open,
            "dragging a card must not accidentally open Commit Inspector on release"
        );

        // 2. Subsequent mouse motion must NOT keep dragging the card.
        cx.update_window(window, |_, window, cx| {
            let _ = window.dispatch_event(mouse_move(after, None), cx);
            window.render_frame(cx);
        })
        .unwrap();
        let offset_after_move =
            view.read_with(cx, |v, _| v.manual_offsets.commits.get("feat2").copied());
        assert_eq!(offset_after_move, offset_after_drop);

        // 3. Tidy button must appear and reset offsets back to clean auto-layout.
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            let _ = window.find("canvas-tidy-layout");
            window.click("canvas-tidy-layout", cx);
            window.render_frame(cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert!(view.read_with(cx, |v, _| v.manual_offsets.is_empty()));
    }

    #[gpui_kit::test]
    async fn fast_same_frame_drag_and_off_window_release_never_stick(cx: &mut TestAppContext) {
        let (window, view) = mount_canvas(cx);

        let start = view.read_with(cx, |v, _| {
            screen_center_of_rect(v, v.scene.working_hub.hub_rect)
        });
        let end = point(start.x + px(48.0), start.y + px(24.0));

        // Same-frame Down + Move + Up without intermediate render_frame (Windows batch!).
        cx.update_window(window, |_, window, cx| {
            let _ = window.dispatch_event(mouse_down(start), cx);
            let _ = window.dispatch_event(mouse_move(end, Some(MouseButton::Left)), cx);
            let _ = window.dispatch_event(mouse_up(end), cx);
            window.render_frame(cx);
        })
        .unwrap();
        assert!(
            view.read_with(cx, |v, _| v.drag_target.is_none()),
            "same-frame drag + release must never leave drag_target stuck"
        );

        // Off-window release: Down + Move(Left), then Move(None) without MouseUp.
        cx.update_window(window, |_, window, cx| {
            let _ = window.dispatch_event(mouse_down(end), cx);
            window.render_frame(cx);
            let _ = window.dispatch_event(
                mouse_move(point(end.x + px(20.0), end.y), Some(MouseButton::Left)),
                cx,
            );
            let _ = window.dispatch_event(mouse_move(point(end.x + px(40.0), end.y), None), cx);
            window.render_frame(cx);
        })
        .unwrap();
        assert!(
            view.read_with(cx, |v, _| v.drag_target.is_none()),
            "Move with pressed_button=None must immediately release drag"
        );
    }

    #[gpui_kit::test]
    async fn clicking_commit_card_without_dragging_opens_inspector(cx: &mut TestAppContext) {
        let (window, view) = mount_canvas(cx);
        let center = view.read_with(cx, |v, _| {
            let commit = v
                .scene
                .commit_by_hash("feat2")
                .expect("HEAD commit card must be in scene");
            screen_center_of_rect(v, commit.card_rect)
        });

        cx.update_window(window, |_, window, cx| {
            let _ = window.dispatch_event(mouse_down(center), cx);
            let _ = window.dispatch_event(mouse_up(center), cx);
            window.render_frame(cx);
        })
        .unwrap();
        cx.run_until_parked();

        assert_eq!(
            view.read_with(cx, |v, _| v.inspector.clone()),
            Some(InspectorPanel::Commit("feat2".into()))
        );
    }

    #[gpui_kit::test]
    async fn filter_popover_scope_depth_toggles_and_collapse_satellites_update_scene(
        cx: &mut TestAppContext,
    ) {
        let (window, view) = mount_canvas(cx);

        // Open Filter popover
        cx.update_window(window, |_, window, cx| {
            window.click("canvas-filter-trigger", cx);
            window.render_frame(cx);
            let _ = window.find("canvas-scope-current");
        })
        .unwrap();

        // Scope: Current branch (must hide wt001 and old01)
        cx.update_window(window, |_, window, cx| {
            window.click("canvas-scope-current", cx);
            window.render_frame(cx);
        })
        .unwrap();
        let current_hashes: HashSet<String> = view.read_with(cx, |v, _| {
            v.scene
                .commits
                .iter()
                .map(|c| c.full_hash.clone())
                .collect()
        });
        assert!(current_hashes.contains("feat2"));
        assert!(!current_hashes.contains("wt001"));
        assert!(!current_hashes.contains("old01"));

        // Scope: Branch + derived (main) -> keeps main1 + feat2 + wt001, excludes old01!
        cx.update_window(window, |_, window, cx| {
            window.click("canvas-scope-derived", cx);
            window.render_frame(cx);
        })
        .unwrap();
        let derived_hashes: HashSet<String> = view.read_with(cx, |v, _| {
            v.scene
                .commits
                .iter()
                .map(|c| c.full_hash.clone())
                .collect()
        });
        assert!(derived_hashes.contains("main1"));
        assert!(derived_hashes.contains("feat2"));
        assert!(derived_hashes.contains("wt001"));
        assert!(!derived_hashes.contains("old01"));

        // Depth: 5 commits max
        cx.update_window(window, |_, window, cx| {
            window.click("canvas-depth-5", cx);
            window.render_frame(cx);
        })
        .unwrap();
        assert!(view.read_with(cx, |v, _| v.scene.commits.len() <= 5));

        // Collapse satellites + Reduce motion toggles
        cx.update_window(window, |_, window, cx| {
            window.click("canvas-toggle-collapse-sats", cx);
            window.click("canvas-toggle-reduced-motion", cx);
            window.render_frame(cx);
        })
        .unwrap();
        assert!(view.read_with(cx, |v, _| v.scene.working_hub.satellites.is_empty()));
        assert!(view.read_with(cx, |v, _| v.animator.reduced_motion));

        // Compact cards are default; toggling Show commit details expands commit card height
        assert!(view.read_with(cx, |v, _| {
            !v.filter.show_commit_details
                && v.scene
                    .commits
                    .iter()
                    .all(|c| (c.card_rect.height - crate::layout::COMPACT_CARD_HEIGHT).abs() < 0.01)
        }));
        cx.update_window(window, |_, window, cx| {
            window.click("canvas-toggle-commit-details", cx);
            window.render_frame(cx);
        })
        .unwrap();
        assert!(view.read_with(cx, |v, _| {
            v.filter.show_commit_details
                && v.scene
                    .commits
                    .iter()
                    .all(|c| (c.card_rect.height - crate::layout::CARD_HEIGHT).abs() < 0.01)
        }));

        // Reset filter restores default
        cx.update_window(window, |_, window, cx| {
            window.click("canvas-filter-reset", cx);
            window.render_frame(cx);
        })
        .unwrap();
        assert!(view.read_with(cx, |v, _| v.filter.is_default()));
    }

    #[gpui_kit::test]
    async fn zen_button_and_hub_collapse_pill_work_reliably(cx: &mut TestAppContext) {
        let (window, view) = mount_canvas(cx);
        let zen_toggles = Arc::new(AtomicUsize::new(0));
        let zen_counter = Arc::clone(&zen_toggles);
        let _sub = cx.update(|cx| {
            cx.subscribe(&view, move |_, event: &CanvasViewEvent, _| {
                if matches!(event, CanvasViewEvent::ToggleZenMode) {
                    zen_counter.fetch_add(1, Ordering::SeqCst);
                }
            })
        });

        // Click Zen button in top-right HUD -> emits ToggleZenMode
        cx.update_window(window, |_, window, cx| {
            window.click("canvas-zen-mode", cx);
            window.render_frame(cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(zen_toggles.load(Ordering::SeqCst), 1);

        // Collapse satellites pill directly on Working Tree Hub -> folds without opening inspector
        cx.update_window(window, |_, window, cx| {
            window.click("canvas-hub-collapse-satellites", cx);
            window.render_frame(cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert!(view.read_with(cx, |v, _| v.filter.collapse_satellites));
        assert!(view.read_with(cx, |v, _| v.scene.working_hub.satellites.is_empty()));
        assert!(view.read_with(cx, |v, _| v.inspector.is_none()));
    }

    #[gpui_kit::test]
    async fn twenty_dirty_files_render_scrollable_list_card_and_collapse_cleanly(
        cx: &mut TestAppContext,
    ) {
        let mut snap = sample_rich_snapshot();
        snap.working_tree.files = (0..20)
            .map(|i| {
                test_file(
                    &format!("src/module_{i:02}/service_{i:02}.rs"),
                    12 + i as u64,
                    3,
                )
            })
            .collect();
        snap.working_tree.unstaged_count = 20;
        snap.working_tree.total_additions =
            snap.working_tree.files.iter().map(|f| f.additions).sum();
        snap.working_tree.total_deletions =
            snap.working_tree.files.iter().map(|f| f.deletions).sum();

        let (window, view) = mount_canvas_with_snapshot(snap, cx);

        // 20 files -> compact scrollable card, zero individual satellites.
        let list_rect = view.read_with(cx, |v, _| {
            assert!(
                v.scene.working_hub.satellites.is_empty(),
                "6+ dirty files should switch to scrollable list card instead of satellites"
            );
            v.scene
                .working_hub
                .file_list_rect
                .expect("expected scrollable file_list_rect for 20 dirty files")
        });

        // Clicking a row inside the scrollable card opens Diff Spotlight.
        let first_row_pos = view.read_with(cx, |v, _| {
            let bounds = v.viewport_bounds.get();
            let (sx, sy) = v
                .camera
                .world_to_screen((list_rect.x + list_rect.width * 0.5, list_rect.y + 52.0));
            point(bounds.origin.x + px(sx), bounds.origin.y + px(sy))
        });
        cx.update_window(window, |_, window, cx| {
            let _ = window.dispatch_event(mouse_down(first_row_pos), cx);
            let _ = window.dispatch_event(mouse_up(first_row_pos), cx);
            window.render_frame(cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert!(
            view.read_with(cx, |v, _| v.diff_drawer.is_some()),
            "clicking a file row in the scrollable Changed Files card must open Diff Spotlight"
        );

        // Close Diff Spotlight modal first so the canvas hub behind it is interactive again.
        cx.update_window(window, |_, window, cx| {
            window.click("drawer-close", cx);
            window.render_frame(cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert!(
            view.read_with(cx, |v, _| v.diff_drawer.is_none()),
            "closing Diff Spotlight must dismiss the modal overlay"
        );

        // Clicking the collapse pill on Working Changes Hub hides the scrollable card cleanly.
        cx.update_window(window, |_, window, cx| {
            window.click("canvas-hub-collapse-satellites", cx);
            window.render_frame(cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert!(
            view.read_with(cx, |v, _| v.scene.working_hub.file_list_rect.is_none()),
            "collapsing changed files must hide the scrollable list card"
        );
    }

    #[gpui_kit::test]
    async fn dragging_changed_files_card_and_worktree_card_moves_them_and_tidy_resets(
        cx: &mut TestAppContext,
    ) {
        let mut snap = sample_rich_snapshot();
        snap.working_tree.files = (0..20)
            .map(|i| test_file(&format!("src/mod_{i:02}/file_{i:02}.rs"), 10, 2))
            .collect();
        snap.working_tree.unstaged_count = 20;
        snap.working_tree.total_additions = 200;
        snap.working_tree.total_deletions = 40;

        let (window, view) = mount_canvas_with_snapshot(snap, cx);

        // 1. Drag Changed Files (20) by its header bar
        let fl_header_start = view.read_with(cx, |v, _| {
            let bounds = v.viewport_bounds.get();
            let hub_sr = hub_screen_rect(&v.scene, &v.camera, v.orientation);
            let head_sr = v.scene.commits.iter().find(|c| c.is_head).map(|c| {
                commit_screen_rect(c, &v.camera, v.orientation, v.filter.show_commit_details)
            });
            let list_rect = v
                .scene
                .working_hub
                .file_list_rect
                .expect("file_list_rect must exist");
            let sr =
                file_list_screen_rect(list_rect, hub_sr, head_sr, &v.camera, v.orientation, false);
            point(
                bounds.origin.x + px(sr.x + sr.width * 0.5),
                bounds.origin.y + px(sr.y + 14.0),
            )
        });
        let fl_end = point(fl_header_start.x + px(72.0), fl_header_start.y + px(48.0));

        cx.update_window(window, |_, window, cx| {
            let _ = window.dispatch_event(mouse_down(fl_header_start), cx);
            window.render_frame(cx);
            let _ = window.dispatch_event(mouse_move(fl_end, Some(MouseButton::Left)), cx);
            window.render_frame(cx);
            let _ = window.dispatch_event(mouse_up(fl_end), cx);
            window.render_frame(cx);
        })
        .unwrap();
        cx.run_until_parked();

        let (fl_offset, drag_active, diff_open) = view.read_with(cx, |v, _| {
            (
                v.manual_offsets.file_list,
                v.drag_target.is_some(),
                v.diff_drawer.is_some(),
            )
        });
        assert!(
            fl_offset.0.abs() > 40.0 && fl_offset.1.abs() > 20.0,
            "dragging Changed Files header must move file_list offset, got {fl_offset:?}"
        );
        assert!(!drag_active, "drag must release cleanly on MouseUp");
        assert!(!diff_open, "dragging header must not open diff spotlight");

        // 2. Drag linked worktree mini-hub card
        let wt_start = view.read_with(cx, |v, _| {
            let bounds = v.viewport_bounds.get();
            let wt = v
                .scene
                .worktree_badges
                .first()
                .expect("linked worktree badge must exist");
            let sr = worktree_screen_rect(wt, &v.camera, v.orientation, false);
            point(
                bounds.origin.x + px(sr.center().0),
                bounds.origin.y + px(sr.center().1),
            )
        });
        let wt_end = point(wt_start.x + px(55.0), wt_start.y + px(35.0));

        cx.update_window(window, |_, window, cx| {
            let _ = window.dispatch_event(mouse_down(wt_start), cx);
            window.render_frame(cx);
            let _ = window.dispatch_event(mouse_move(wt_end, Some(MouseButton::Left)), cx);
            window.render_frame(cx);
            let _ = window.dispatch_event(mouse_up(wt_end), cx);
            window.render_frame(cx);
        })
        .unwrap();
        cx.run_until_parked();

        let (wt_moved, drag_active2, inspector_open) = view.read_with(cx, |v, _| {
            (
                !v.manual_offsets.worktrees.is_empty(),
                v.drag_target.is_some(),
                v.inspector.is_some(),
            )
        });
        assert!(
            wt_moved,
            "dragging worktree card must store worktree offset"
        );
        assert!(
            !drag_active2,
            "worktree drag must release cleanly on MouseUp"
        );
        assert!(
            !inspector_open,
            "dragging worktree card must not accidentally open inspector"
        );

        // 3. Tidy resets both file_list and worktree offsets cleanly.
        cx.update_window(window, |_, window, cx| {
            window.click("canvas-tidy-layout", cx);
            window.render_frame(cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert!(view.read_with(cx, |v, _| v.manual_offsets.is_empty()));
    }

    fn build_dense_stress_snapshot(file_count: usize) -> ObserveSnapshot {
        let mut commits = vec![
            test_commit(
                "m_head",
                "Merge branch 'feature/billing' into development",
                "HEAD -> refs/heads/development",
                "dev_4 bill_2",
            ),
            test_commit(
                "wt_b2",
                "Worktree B: live telemetry stream",
                "refs/heads/t3/telemetry-stream",
                "dev_3",
            ),
            test_commit(
                "wt_a2",
                "Worktree A: workspace groups UI",
                "refs/heads/t3/repo-workspace-groups",
                "dev_4",
            ),
            test_commit(
                "bill_2",
                "Billing: multi-currency invoice export",
                "refs/heads/feature/billing",
                "bill_1",
            ),
            test_commit("dev_4", "Dashboard: filter by portfolio", "", "dev_3"),
            test_commit(
                "exp_2",
                "Experiment: new search tokenizer",
                "refs/heads/feature/search-v2",
                "exp_1",
            ),
            test_commit("bill_1", "Billing: core tax calculator", "", "dev_2"),
            test_commit("dev_3", "Merge branch 'feature/alerts'", "", "dev_2 alt_1"),
            test_commit(
                "alt_1",
                "Alerts: SSE reconnect backoff",
                "refs/heads/feature/alerts",
                "dev_1",
            ),
            test_commit("exp_1", "Experiment: index builder", "", "dev_1"),
            test_commit("dev_2", "Auth: stricter password policy", "", "dev_1"),
            test_commit("dev_1", "API: rate limiter middleware", "", "base_0"),
        ];
        // Extend to 25 total commits along the base spine.
        let mut prev = "base_0".to_string();
        for i in 0..13 {
            let parent = if i == 12 {
                String::new()
            } else {
                format!("base_{}", i + 1)
            };
            commits.push(test_commit(
                &prev,
                &format!("Base history commit #{i}"),
                if i == 0 { "refs/heads/main" } else { "" },
                &parent,
            ));
            prev = parent;
        }

        let files: Vec<WorkingFileEntry> = (0..file_count)
            .map(|i| test_file(&format!("src/mod_{i:02}/component_{i:02}.ts"), 14, 3))
            .collect();
        let total_additions = files.iter().map(|f| f.additions).sum();
        let total_deletions = files.iter().map(|f| f.deletions).sum();

        ObserveSnapshot {
            repo_name: "stress-repo".into(),
            repo_path: "/tmp/stress-repo".into(),
            current_branch: "development".into(),
            head_hash: Some("m_head".into()),
            branches: BranchesOverview {
                current: "development".into(),
                all: vec![
                    "development".into(),
                    "main".into(),
                    "feature/billing".into(),
                    "feature/alerts".into(),
                    "feature/search-v2".into(),
                    "t3/repo-workspace-groups".into(),
                    "t3/telemetry-stream".into(),
                ],
                ..Default::default()
            },
            commits,
            working_tree: WorkingTreeSnapshot {
                files,
                total_additions,
                total_deletions,
                staged_count: 0,
                unstaged_count: file_count,
            },
            worktrees: vec![
                ObservedWorktree {
                    name: "stress-repo".into(),
                    path: "/tmp/stress-repo".into(),
                    branch: Some("development".into()),
                    head_hash: Some("m_head".into()),
                    is_main: true,
                    is_current: true,
                    dirty_files: file_count,
                    additions: total_additions,
                    deletions: total_deletions,
                },
                ObservedWorktree {
                    name: "t3-1889672b-d079b1659f5b5fa8".into(),
                    path: "/tmp/t3-1889672b-d079b1659f5b5fa8".into(),
                    branch: Some("t3/repo-workspace-groups".into()),
                    head_hash: Some("wt_a2".into()),
                    is_main: false,
                    is_current: false,
                    dirty_files: 3,
                    additions: 45,
                    deletions: 7,
                },
                ObservedWorktree {
                    name: "t3-99aa77bb-ccddeeff00112233".into(),
                    path: "/tmp/t3-99aa77bb-ccddeeff00112233".into(),
                    branch: Some("t3/telemetry-stream".into()),
                    head_hash: Some("wt_b2".into()),
                    is_main: false,
                    is_current: false,
                    dirty_files: 0,
                    additions: 0,
                    deletions: 0,
                },
            ],
            timestamp_ms: 2000,
            agents: Vec::new(),
        }
    }

    fn build_linear_snapshot(file_count: usize) -> ObserveSnapshot {
        let files: Vec<WorkingFileEntry> = (0..file_count)
            .map(|i| test_file(&format!("src/file_{i}.rs"), 8, 2))
            .collect();
        let total_additions = files.iter().map(|f| f.additions).sum();
        let total_deletions = files.iter().map(|f| f.deletions).sum();
        ObserveSnapshot {
            repo_name: "linear-repo".into(),
            repo_path: "/tmp/linear-repo".into(),
            current_branch: "main".into(),
            head_hash: Some("c4".into()),
            commits: vec![
                test_commit("c4", "Commit 4", "HEAD -> refs/heads/main", "c3"),
                test_commit("c3", "Commit 3", "", "c2"),
                test_commit("c2", "Commit 2", "", "c1"),
                test_commit("c1", "Commit 1", "", "c0"),
                test_commit("c0", "Initial commit", "", ""),
            ],
            working_tree: WorkingTreeSnapshot {
                files,
                total_additions,
                total_deletions,
                staged_count: 0,
                unstaged_count: file_count,
            },
            ..Default::default()
        }
    }

    #[test]
    fn screen_space_stress_matrix_has_zero_overlaps_across_zooms_shapes_and_file_counts() {
        let zooms = [0.35_f32, 0.48, 0.59, 0.65, 0.78, 1.0, 1.35];
        let file_counts = [0usize, 1, 4, 5, 6, 25];
        let orientations = [CanvasOrientation::Vertical, CanvasOrientation::Horizontal];
        let detail_modes = [false, true];
        let mut checked_cases = 0usize;

        for shape_idx in 0..3 {
            let shape_name = match shape_idx {
                0 => "linear_5",
                1 => "multi_merge_wt",
                _ => "dense_25_5lanes_2wt",
            };
            for &file_count in &file_counts {
                let mut snap = match shape_idx {
                    0 => build_linear_snapshot(file_count),
                    1 => {
                        let mut s = sample_rich_snapshot();
                        s.working_tree.files = (0..file_count)
                            .map(|i| test_file(&format!("src/f_{i}.rs"), 10, 1))
                            .collect();
                        s.working_tree.unstaged_count = file_count;
                        s.working_tree.total_additions =
                            s.working_tree.files.iter().map(|f| f.additions).sum();
                        s.working_tree.total_deletions =
                            s.working_tree.files.iter().map(|f| f.deletions).sum();
                        s
                    }
                    _ => build_dense_stress_snapshot(file_count),
                };
                // Give worktrees deterministic head hashes
                let _ = &mut snap;

                for &orientation in &orientations {
                    for &show_commit_details in &detail_modes {
                        let filter = CanvasFilter {
                            show_commit_details,
                            ..CanvasFilter::default()
                        };
                        let scene = CanvasScene::build_filtered(
                            &snap,
                            orientation,
                            &filter,
                            &CanvasManualOffsets::default(),
                        );

                        for &zoom in &zooms {
                            let mut camera = Camera::new();
                            camera.zoom = zoom;
                            camera.target_zoom = zoom;

                            let mut boxes: Vec<(String, CanvasRect)> = Vec::new();
                            for c in &scene.commits {
                                boxes.push((
                                    format!("commit:{}", c.hash),
                                    commit_screen_rect(
                                        c,
                                        &camera,
                                        orientation,
                                        show_commit_details,
                                    ),
                                ));
                            }
                            let hub_sr = hub_screen_rect(&scene, &camera, orientation);
                            boxes.push(("hub".to_string(), hub_sr));

                            let head_sr = scene
                                .commits
                                .iter()
                                .find(|c| c.is_head)
                                .or_else(|| scene.commits.first())
                                .map(|c| {
                                    commit_screen_rect(c, &camera, orientation, show_commit_details)
                                });

                            if !scene.working_hub.satellites.is_empty() {
                                if zoom < SATELLITE_FOLD_ZOOM_THRESHOLD {
                                    boxes.push((
                                        "sat_summary".to_string(),
                                        folded_satellites_summary_screen_rect(hub_sr),
                                    ));
                                } else {
                                    for sat in &scene.working_hub.satellites {
                                        boxes.push((
                                            format!("sat:{}", sat.path),
                                            satellite_screen_rect(sat, hub_sr, &camera, false),
                                        ));
                                    }
                                }
                            }

                            if let Some(fl) = scene.working_hub.file_list_rect {
                                boxes.push((
                                    "file_list".to_string(),
                                    file_list_screen_rect(
                                        fl,
                                        hub_sr,
                                        head_sr,
                                        &camera,
                                        orientation,
                                        false,
                                    ),
                                ));
                            }

                            for wt in &scene.worktree_badges {
                                boxes.push((
                                    format!("wt:{}", wt.name),
                                    worktree_screen_rect(wt, &camera, orientation, false),
                                ));
                            }

                            for i in 0..boxes.len() {
                                for j in (i + 1)..boxes.len() {
                                    let (name_a, rect_a) = &boxes[i];
                                    let (name_b, rect_b) = &boxes[j];
                                    assert!(
                                        !rect_a.intersects(rect_b),
                                        "Screen-space overlap in shape={shape_name}, files={file_count}, orient={orientation:?}, details={show_commit_details}, zoom={zoom}: `{name_a}` ({rect_a:?}) overlaps `{name_b}` ({rect_b:?})"
                                    );
                                }
                            }
                            checked_cases += 1;
                        }
                    }
                }
            }
        }
        assert_eq!(checked_cases, 3 * 6 * 2 * 2 * 7);
    }

    #[gpui_kit::test]
    async fn clicking_worktree_card_inspects_linked_worktree_branch_diff_and_working_tree(
        cx: &mut TestAppContext,
    ) {
        let (window, view) = mount_canvas(cx);

        // 1. Click the linked worktree badge card -> selects worktree and opens Branch Diff tab.
        let wt_center = view.read_with(cx, |v, _| {
            let bounds = v.viewport_bounds.get();
            let wt = v
                .scene
                .worktree_badges
                .first()
                .expect("linked worktree badge must exist");
            let sr = worktree_screen_rect(wt, &v.camera, v.orientation, false);
            point(
                bounds.origin.x + px(sr.center().0),
                bounds.origin.y + px(sr.center().1),
            )
        });
        cx.update_window(window, |_, window, cx| {
            let _ = window.dispatch_event(mouse_down(wt_center), cx);
            let _ = window.dispatch_event(mouse_up(wt_center), cx);
            window.render_frame(cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| window.render_frame(cx))
            .unwrap();

        let (selected_wt, tab, bn_ready, wt_ready) = view.read_with(cx, |v, _| {
            (
                v.selected_worktree.clone(),
                v.inspector_tab,
                matches!(&v.branch_diff_state, BranchDiffState::Ready(d) if d.files.len() == 2 && d.base_ref == "main"),
                matches!(&v.worktree_tree_state, WorktreeTreeState::Ready(t) if t.files.len() == 2),
            )
        });
        assert_eq!(selected_wt.as_deref(), Some("/tmp/mergeon-agent-wt"));
        assert_eq!(tab, ChangesInspectorTab::BranchNet);
        assert!(bn_ready, "linked worktree branch net diff should load");
        assert!(wt_ready, "linked worktree working tree should load");

        // 2. Open the first net branch diff file -> opens Diff Spotlight with BranchNetFile target and 2 siblings.
        cx.update(|cx| {
            view.update(cx, |v, cx| v.open_first_branch_diff_file(cx));
        });
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| window.render_frame(cx))
            .unwrap();
        let (drawer_target, sibling_count) = view.read_with(cx, |v, _| {
            (
                v.diff_drawer.as_ref().map(|d| d.target.clone()),
                v.diff_sibling_files().len(),
            )
        });
        assert_eq!(
            drawer_target,
            Some(ObserveDiffTarget::BranchNetFile {
                base_ref: "main".into(),
                path: "src/agent_runner.rs".into(),
                untracked: false,
                worktree: Some("/tmp/mergeon-agent-wt".into()),
            })
        );
        assert_eq!(sibling_count, 2);

        // 3. Step to next sibling inside Diff Spotlight, then close drawer and switch to Working Tree tab.
        cx.update_window(window, |_, window, cx| {
            window.click("drawer-next-file", cx);
            window.render_frame(cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(
            view.read_with(cx, |v, _| v.diff_drawer.as_ref().map(|d| d.path.clone())),
            Some("src/auth.rs".to_string())
        );

        cx.update_window(window, |_, window, cx| {
            window.click("drawer-close", cx);
            window.render_frame(cx);
            window.click("wf-tab-working-tree", cx);
            window.render_frame(cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(
            view.read_with(cx, |v, _| v.inspector_tab),
            ChangesInspectorTab::WorkingTree
        );

        // 4. Click "Root" button -> switches back to main repository checkout.
        cx.update_window(window, |_, window, cx| {
            window.click("wf-inspector-back-root", cx);
            window.render_frame(cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(view.read_with(cx, |v, _| v.selected_worktree.clone()), None);
    }

    #[gpui_kit::test]
    async fn worktree_switcher_popover_and_branch_diff_base_picker_work_cleanly(
        cx: &mut TestAppContext,
    ) {
        let (window, view) = mount_canvas(cx);

        // 1. Open Branch Diff directly from top-left HUD button.
        cx.update_window(window, |_, window, cx| {
            window.click("canvas-branch-diff-trigger", cx);
            window.render_frame(cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| window.render_frame(cx))
            .unwrap();
        assert!(view.read_with(cx, |v, _| {
            matches!(v.inspector, Some(InspectorPanel::WorkingFiles))
                && v.inspector_tab == ChangesInspectorTab::BranchNet
                && matches!(&v.branch_diff_state, BranchDiffState::Ready(d) if d.base_ref == "main")
        }));

        // 2. Switch base branch chip to `develop`.
        cx.update_window(window, |_, window, cx| {
            window.click("branch-diff-base-develop", cx);
            window.render_frame(cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert!(view.read_with(cx, |v, _| {
            matches!(&v.branch_diff_state, BranchDiffState::Ready(d) if d.base_ref == "develop")
        }));

        // 3. Open Worktree Switcher popover, verify background click closes it,
        // then reopen and switch to linked worktree.
        cx.update_window(window, |_, window, cx| {
            window.click("canvas-worktree-trigger", cx);
            window.render_frame(cx);
        })
        .unwrap();
        assert!(view.read_with(cx, |v, _| v.worktree_popover_open));

        cx.update_window(window, |_, window, cx| {
            let empty_spot = point(px(640.0), px(700.0));
            let _ = window.dispatch_event(mouse_down(empty_spot), cx);
            let _ = window.dispatch_event(mouse_up(empty_spot), cx);
            window.render_frame(cx);
        })
        .unwrap();
        assert!(!view.read_with(cx, |v, _| v.worktree_popover_open));

        cx.update_window(window, |_, window, cx| {
            window.click("canvas-worktree-trigger", cx);
            window.render_frame(cx);
        })
        .unwrap();
        assert!(view.read_with(cx, |v, _| v.worktree_popover_open));

        cx.update(|cx| {
            view.update(cx, |v, cx| {
                v.select_worktree(Some("/tmp/mergeon-agent-wt".into()), cx);
            });
        });
        cx.run_until_parked();
        cx.update_window(window, |_, window, cx| window.render_frame(cx))
            .unwrap();
        assert_eq!(
            view.read_with(cx, |v, _| (
                v.worktree_popover_open,
                v.selected_worktree.clone()
            )),
            (false, Some("/tmp/mergeon-agent-wt".to_string()))
        );

        // 4. Large BranchNet list caps visible rows and expands via "Show +N".
        let large_files: Vec<NetBranchFileChange> = (0..(BRANCH_NET_VISIBLE_PAGE_SIZE + 25))
            .map(|i| NetBranchFileChange {
                path: format!("src/file_{i:04}.rs"),
                status: "M".into(),
                additions: 1,
                deletions: 0,
                untracked: false,
                in_working_tree: false,
            })
            .collect();
        cx.update(|cx| {
            view.update(cx, |v, cx| {
                v.branch_diff_state = BranchDiffState::Ready(NetBranchDiff {
                    base_ref: "main".into(),
                    merge_base: Some("abc1234".into()),
                    current_branch: "feature/large".into(),
                    commits_ahead: 1,
                    files: large_files,
                    total_additions: (BRANCH_NET_VISIBLE_PAGE_SIZE + 25) as u64,
                    total_deletions: 0,
                    available_bases: vec!["main".into()],
                });
                cx.notify();
            });
        });
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window.click("branch-net-show-more", cx);
            window.render_frame(cx);
        })
        .unwrap();
        assert_eq!(
            view.read_with(cx, |v, _| v.branch_net_visible_limit),
            BRANCH_NET_VISIBLE_PAGE_SIZE * 2
        );
    }
}
