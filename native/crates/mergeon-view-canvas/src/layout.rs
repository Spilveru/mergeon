//! Pure, GPUI-free spatial layout engine for the Live Canvas.
//!
//! Computes deterministic branch lanes (via `mergeon-model`), Bézier branch
//! edges, commit card bounding boxes, and the Live Working Tree Hub +
//! animated file satellites for both [`CanvasOrientation::Horizontal`] and
//! [`CanvasOrientation::Vertical`] layouts.

use std::collections::{HashMap, HashSet};

use mergeon_git_query::Commit;
use mergeon_model::commit_view_utils::{
    CommitRow, RawCommit, RefType, build_commit_graph, get_graph_color, graph_lane_count,
    is_head_commit, normalize_raw_commit,
};
use mergeon_observe::{ObserveSnapshot, ObservedWorktree, WorkingFileEntry};

/// Maximum number of dirty working-tree file cards fanned around the hub.
/// Additional files are summarized by an overflow pill that opens the full list.
pub const MAX_VISIBLE_SATELLITES: usize = 14;

/// Commit card dimensions in world units (Standard zoom = 1.0).
pub const CARD_WIDTH: f32 = 248.0;
/// Expanded commit card height when `CanvasFilter::show_commit_details` is enabled.
pub const CARD_HEIGHT: f32 = 114.0;
/// Compact commit card height (clean default: branch badges + title + short hash).
pub const COMPACT_CARD_HEIGHT: f32 = 54.0;

/// Horizontal orientation spacing.
pub const H_STEP_X: f32 = 308.0;
pub const H_LANE_STEP_Y: f32 = 192.0;
pub const H_LANE_STEP_Y_COMPACT: f32 = 126.0;
pub const H_CARD_OFFSET_Y: f32 = 18.0;

/// Vertical orientation spacing.
pub const V_STEP_Y: f32 = 162.0;
pub const V_STEP_Y_COMPACT: f32 = 96.0;
pub const V_LANE_STEP_X: f32 = 322.0;
pub const V_CARD_OFFSET_X: f32 = 22.0;

/// Working Tree Hub dimensions.
pub const HUB_WIDTH: f32 = 236.0;
pub const HUB_HEIGHT: f32 = 96.0;
/// Minimum world-unit clearance between the commit graph and the Working Tree cluster.
pub const HUB_CLEARANCE: f32 = 56.0;

/// File satellite card dimensions.
pub const SATELLITE_WIDTH: f32 = 236.0;
pub const SATELLITE_HEIGHT: f32 = 54.0;
pub const SATELLITE_GAP_Y: f32 = 14.0;
pub const SATELLITE_COL_GAP_X: f32 = 22.0;
pub const OVERFLOW_HEIGHT: f32 = 34.0;

/// When the working tree has at least this many modified files, switch from
/// individual satellite cards to a compact scrollable "Changed Files" card.
pub const SCROLLABLE_FILES_THRESHOLD: usize = 6;
/// Compact scrollable Changed Files card dimensions (world units at 100% zoom).
pub const FILE_LIST_CARD_WIDTH: f32 = 304.0;
pub const FILE_LIST_CARD_HEIGHT: f32 = 276.0;

/// Linked worktree mini-hub card dimensions.
pub const WORKTREE_BADGE_WIDTH: f32 = 204.0;
pub const WORKTREE_BADGE_HEIGHT: f32 = 58.0;
pub const WORKTREE_BADGE_GAP: f32 = 24.0;

/// Default commit depth shown on the Live Canvas to keep graphs focused.
pub const DEFAULT_CANVAS_DEPTH: usize = 25;

/// Branch/worktree scope displayed on the Live Canvas.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum CanvasScope {
    /// Only the active `HEAD` branch lineage (single clean spine).
    CurrentBranch,
    /// A chosen base branch (or default `main`/`master`) + branches & worktrees forked from it.
    BranchAndDerived { base_branch: Option<String> },
    /// `HEAD` + branches that have an active linked git worktree.
    ActiveWorktrees,
    /// All standard branches (subject to `hide_remote_only` and `depth`).
    #[default]
    AllBranches,
}

/// How far back in history the Live Canvas displays commits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CanvasDepth {
    /// Show at most `N` commits matching the active scope.
    Count(usize),
    /// Show commits ahead of the base branch plus a small base context.
    SinceBase,
}

impl Default for CanvasDepth {
    fn default() -> Self {
        Self::Count(DEFAULT_CANVAS_DEPTH)
    }
}

impl CanvasDepth {
    pub fn short_label(self) -> String {
        match self {
            Self::Count(n) if n >= 10_000 => "All".to_string(),
            Self::Count(n) => n.to_string(),
            Self::SinceBase => "Since base".to_string(),
        }
    }
}

/// Interactive Canvas filtering and visual decluttering options.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CanvasFilter {
    pub scope: CanvasScope,
    pub depth: CanvasDepth,
    /// Hide commits reachable only through remote-tracking refs (`origin/*`)
    /// with no local branch or active worktree pointing to them.
    pub hide_remote_only: bool,
    /// Render linked active git worktrees as live mini-hubs on the Canvas.
    pub show_worktrees: bool,
    /// Fold the primary Working Tree's file satellite cards to keep the canvas compact.
    pub collapse_satellites: bool,
    /// Expand commit cards to show description preview, author, and relative date
    /// directly on the Canvas (off by default for a clean, compact graph).
    pub show_commit_details: bool,
}

impl Default for CanvasFilter {
    fn default() -> Self {
        Self {
            scope: CanvasScope::AllBranches,
            depth: CanvasDepth::Count(DEFAULT_CANVAS_DEPTH),
            hide_remote_only: true,
            show_worktrees: true,
            collapse_satellites: false,
            show_commit_details: false,
        }
    }
}

impl CanvasFilter {
    /// Returns a filter that includes every commit in the snapshot (used by
    /// `CanvasScene::build` for backwards-compatible full-graph construction).
    pub fn unfiltered() -> Self {
        Self {
            scope: CanvasScope::AllBranches,
            depth: CanvasDepth::Count(usize::MAX),
            hide_remote_only: false,
            show_worktrees: true,
            collapse_satellites: false,
            show_commit_details: false,
        }
    }

    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// Lists local branches visible in the snapshot, prioritizing `main`/`master`/`develop`
    /// and the current branch so the user can pick a base branch in one click.
    pub fn available_local_branches(snapshot: &ObserveSnapshot) -> Vec<String> {
        let mut seen = HashSet::new();
        let mut names = Vec::new();

        for name in &snapshot.branches.all {
            if !name.is_empty() && !name.starts_with("remotes/") && seen.insert(name.clone()) {
                names.push(name.clone());
            }
        }
        for commit in &snapshot.commits {
            for r in parse_commit_ref_tokens(&commit.refs) {
                if let ParsedRef::Local(name) = r
                    && seen.insert(name.clone())
                {
                    names.push(name);
                }
            }
        }
        if !snapshot.current_branch.is_empty()
            && snapshot.current_branch != "HEAD"
            && seen.insert(snapshot.current_branch.clone())
        {
            names.push(snapshot.current_branch.clone());
        }

        names.sort_by(|a, b| {
            let rank = |name: &str| -> u8 {
                if name == "main" {
                    0
                } else if name == "master" {
                    1
                } else if name == "develop" || name == "dev" {
                    2
                } else if name == snapshot.current_branch {
                    3
                } else {
                    4
                }
            };
            rank(a).cmp(&rank(b)).then_with(|| a.cmp(b))
        });
        names
    }

    /// Resolves the effective base branch name for `BranchAndDerived` or `SinceBase`.
    pub fn resolved_base_branch(&self, snapshot: &ObserveSnapshot) -> Option<String> {
        if let CanvasScope::BranchAndDerived {
            base_branch: Some(explicit),
        } = &self.scope
            && !explicit.is_empty()
        {
            return Some(explicit.clone());
        }
        let locals = Self::available_local_branches(snapshot);
        for preferred in ["main", "master", "develop", "dev"] {
            if locals.iter().any(|b| b == preferred) {
                return Some(preferred.to_string());
            }
        }
        locals.into_iter().next().or_else(|| {
            (!snapshot.current_branch.is_empty() && snapshot.current_branch != "HEAD")
                .then(|| snapshot.current_branch.clone())
        })
    }

    /// Compact HUD chip summary (e.g. `"All · 25"`, `"main + derived · Since base"`).
    pub fn summary_label(&self, snapshot: &ObserveSnapshot) -> String {
        let scope_label = match &self.scope {
            CanvasScope::AllBranches => "All".to_string(),
            CanvasScope::CurrentBranch => "Current".to_string(),
            CanvasScope::ActiveWorktrees => "Worktrees".to_string(),
            CanvasScope::BranchAndDerived { .. } => {
                let base = self
                    .resolved_base_branch(snapshot)
                    .unwrap_or_else(|| "base".to_string());
                format!("{base} + derived")
            }
        };
        format!("{scope_label} · {}", self.depth.short_label())
    }
}

/// User-driven elastic world-space offsets applied on top of the automatic layout.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CanvasManualOffsets {
    pub commits: HashMap<String, (f32, f32)>,
    pub hub: (f32, f32),
    pub satellites: HashMap<String, (f32, f32)>,
    pub file_list: (f32, f32),
    pub worktrees: HashMap<String, (f32, f32)>,
}

impl CanvasManualOffsets {
    pub fn is_empty(&self) -> bool {
        self.commits.is_empty()
            && self.satellites.is_empty()
            && self.worktrees.is_empty()
            && self.hub.0.abs() < 0.01
            && self.hub.1.abs() < 0.01
            && self.file_list.0.abs() < 0.01
            && self.file_list.1.abs() < 0.01
    }

    pub fn clear(&mut self) {
        self.commits.clear();
        self.hub = (0.0, 0.0);
        self.satellites.clear();
        self.file_list = (0.0, 0.0);
        self.worktrees.clear();
    }

    pub fn translate_commit(&mut self, full_hash: &str, dx: f32, dy: f32) {
        let entry = self
            .commits
            .entry(full_hash.to_string())
            .or_insert((0.0, 0.0));
        entry.0 += dx;
        entry.1 += dy;
    }

    pub fn translate_hub(&mut self, dx: f32, dy: f32) {
        self.hub.0 += dx;
        self.hub.1 += dy;
    }

    pub fn translate_satellite(&mut self, path: &str, dx: f32, dy: f32) {
        let entry = self
            .satellites
            .entry(path.to_string())
            .or_insert((0.0, 0.0));
        entry.0 += dx;
        entry.1 += dy;
    }

    pub fn translate_file_list(&mut self, dx: f32, dy: f32) {
        self.file_list.0 += dx;
        self.file_list.1 += dy;
    }

    pub fn translate_worktree(&mut self, path: &str, dx: f32, dy: f32) {
        let entry = self.worktrees.entry(path.to_string()).or_insert((0.0, 0.0));
        entry.0 += dx;
        entry.1 += dy;
    }
}

/// Primary growth direction of the commit timeline on the canvas.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CanvasOrientation {
    /// Commits flow horizontally with newest/`HEAD` on the right and the Live
    /// Working Tree Hub to the right of `HEAD`.
    #[default]
    Horizontal,
    /// Commits flow top-to-bottom with newest/`HEAD` at the top and the Live
    /// Working Tree Hub above `HEAD`.
    Vertical,
}

impl CanvasOrientation {
    pub fn toggle(self) -> Self {
        match self {
            Self::Horizontal => Self::Vertical,
            Self::Vertical => Self::Horizontal,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Horizontal => "Horizontal",
            Self::Vertical => "Vertical",
        }
    }
}

/// Axis-aligned rectangle in canvas world coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct CanvasRect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl CanvasRect {
    pub const fn new(x: f32, y: f32, width: f32, height: f32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    pub fn from_points(points: &[(f32, f32)]) -> Self {
        let Some(&(first_x, first_y)) = points.first() else {
            return Self::default();
        };
        let mut min_x = first_x;
        let mut max_x = first_x;
        let mut min_y = first_y;
        let mut max_y = first_y;
        for &(x, y) in &points[1..] {
            min_x = min_x.min(x);
            max_x = max_x.max(x);
            min_y = min_y.min(y);
            max_y = max_y.max(y);
        }
        Self::new(min_x, min_y, max_x - min_x, max_y - min_y)
    }

    pub fn right(&self) -> f32 {
        self.x + self.width
    }

    pub fn bottom(&self) -> f32 {
        self.y + self.height
    }

    pub fn center(&self) -> (f32, f32) {
        (self.x + self.width * 0.5, self.y + self.height * 0.5)
    }

    pub fn intersects(&self, other: &CanvasRect) -> bool {
        self.x <= other.right()
            && self.right() >= other.x
            && self.y <= other.bottom()
            && self.bottom() >= other.y
    }

    pub fn contains_point(&self, px: f32, py: f32) -> bool {
        px >= self.x && px <= self.right() && py >= self.y && py <= self.bottom()
    }

    pub fn expanded(&self, margin: f32) -> Self {
        Self::new(
            self.x - margin,
            self.y - margin,
            (self.width + margin * 2.0).max(0.0),
            (self.height + margin * 2.0).max(0.0),
        )
    }

    pub fn union(&self, other: &CanvasRect) -> Self {
        let min_x = self.x.min(other.x);
        let min_y = self.y.min(other.y);
        let max_x = self.right().max(other.right());
        let max_y = self.bottom().max(other.bottom());
        Self::new(min_x, min_y, max_x - min_x, max_y - min_y)
    }
}

/// Classification of a ref badge displayed on a commit card.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BranchBadgeKind {
    Head,
    LocalBranch,
    RemoteBranch,
    Tag,
}

/// A branch/tag/HEAD pill attached to a commit node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchBadge {
    pub kind: BranchBadgeKind,
    pub label: String,
    pub full_name: String,
    pub is_head: bool,
    pub color_spec: String,
}

/// A laid-out commit node and card on the canvas.
#[derive(Debug, Clone, PartialEq)]
pub struct CommitCardNode {
    pub index: usize,
    pub hash: String,
    pub full_hash: String,
    pub title: String,
    /// Full trimmed commit body (multi-line).
    pub description: String,
    /// Compact ~2-line preview rendered directly on Standard cards.
    pub description_preview: String,
    pub author: String,
    pub relative_date: String,
    pub full_date: String,
    pub lane: usize,
    pub color_spec: String,
    pub is_head: bool,
    pub is_merge: bool,
    pub refs: Vec<BranchBadge>,
    pub node_pos: (f32, f32),
    pub card_rect: CanvasRect,
    pub parents: Vec<String>,
}

/// A drawing segment along a card-aware [`BranchEdge`] path.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum EdgeSegment {
    LineTo((f32, f32)),
    CubicTo {
        to: (f32, f32),
        ctrl1: (f32, f32),
        ctrl2: (f32, f32),
    },
}

/// Smooth corridor-routed branch edge connecting a child commit to one of its parents.
#[derive(Debug, Clone, PartialEq)]
pub struct BranchEdge {
    pub from: (f32, f32),
    pub to: (f32, f32),
    pub segments: Vec<EdgeSegment>,
    pub lane: usize,
    pub color_spec: String,
    pub from_hash: String,
    pub to_hash: String,
    pub is_merge: bool,
}

impl BranchEdge {
    /// Conservative axis-aligned bounding box enclosing every path segment hull.
    pub fn bounds(&self) -> CanvasRect {
        let mut pts = Vec::with_capacity(self.segments.len() * 3 + 2);
        pts.push(self.from);
        pts.push(self.to);
        for seg in &self.segments {
            match *seg {
                EdgeSegment::LineTo(p) => pts.push(p),
                EdgeSegment::CubicTo { to, ctrl1, ctrl2 } => {
                    pts.push(ctrl1);
                    pts.push(ctrl2);
                    pts.push(to);
                }
            }
        }
        CanvasRect::from_points(&pts).expanded(8.0)
    }

    /// Samples world-space points along every segment (used for geometric tests).
    pub fn sample_points(&self, steps_per_segment: usize) -> Vec<(f32, f32)> {
        let steps = steps_per_segment.max(2);
        let mut out = Vec::new();
        let mut cur = self.from;
        for seg in &self.segments {
            match *seg {
                EdgeSegment::LineTo(end) => {
                    for i in 1..=steps {
                        let t = i as f32 / steps as f32;
                        out.push((cur.0 + (end.0 - cur.0) * t, cur.1 + (end.1 - cur.1) * t));
                    }
                    cur = end;
                }
                EdgeSegment::CubicTo { to, ctrl1, ctrl2 } => {
                    for i in 1..=steps {
                        let t = i as f32 / steps as f32;
                        out.push(eval_cubic_bezier(cur, ctrl1, ctrl2, to, t));
                    }
                    cur = to;
                }
            }
        }
        out
    }
}

/// A dirty working-tree file orbiting the Live Working Changes Hub.
#[derive(Debug, Clone, PartialEq)]
pub struct FileSatelliteNode {
    pub path: String,
    pub basename: String,
    pub dir_prefix: String,
    pub status: String,
    pub staged: bool,
    pub unstaged: bool,
    pub untracked: bool,
    pub additions: u64,
    pub deletions: u64,
    pub rect: CanvasRect,
    /// Point on the satellite card where its connector terminates.
    pub anchor: (f32, f32),
    /// Point on the Working Changes Hub where the connector originates.
    pub hub_exit: (f32, f32),
}

/// Layout of the Live Working Changes Hub and its orbiting dirty-file satellites
/// (or compact scrollable Changed Files card when 6+ files are modified).
#[derive(Debug, Clone, PartialEq)]
pub struct WorkingHubLayout {
    pub hub_pos: (f32, f32),
    pub hub_rect: CanvasRect,
    pub wire_from_head: ((f32, f32), (f32, f32)),
    pub wire_ctrl1: (f32, f32),
    pub wire_ctrl2: (f32, f32),
    pub satellites: Vec<FileSatelliteNode>,
    pub overflow_count: usize,
    pub overflow_rect: Option<CanvasRect>,
    /// Populated instead of individual satellites when `total_files >= SCROLLABLE_FILES_THRESHOLD`.
    pub file_list_rect: Option<CanvasRect>,
    pub file_list_anchor: Option<(f32, f32)>,
    pub file_list_hub_exit: Option<(f32, f32)>,
    pub total_files: usize,
    pub total_additions: u64,
    pub total_deletions: u64,
    pub staged_count: usize,
    pub unstaged_count: usize,
}

impl WorkingHubLayout {
    pub fn is_clean(&self) -> bool {
        self.total_files == 0
    }
}

/// Live mini-hub representing an active linked git worktree attached to a visible commit.
#[derive(Debug, Clone, PartialEq)]
pub struct WorktreeBadgeNode {
    pub name: String,
    pub path: String,
    pub branch: Option<String>,
    pub head_hash: String,
    pub dirty_files: usize,
    pub additions: u64,
    pub deletions: u64,
    pub rect: CanvasRect,
    pub wire_from_commit: ((f32, f32), (f32, f32)),
    pub wire_ctrl1: (f32, f32),
    pub wire_ctrl2: (f32, f32),
}

impl WorktreeBadgeNode {
    pub fn is_clean(&self) -> bool {
        self.dirty_files == 0
    }
}

/// Complete laid-out scene for the Live Canvas.
#[derive(Debug, Clone, PartialEq)]
pub struct CanvasScene {
    pub orientation: CanvasOrientation,
    pub commits: Vec<CommitCardNode>,
    pub edges: Vec<BranchEdge>,
    pub working_hub: WorkingHubLayout,
    pub worktree_badges: Vec<WorktreeBadgeNode>,
    pub bounds: CanvasRect,
    pub head_pos: (f32, f32),
    pub head_hash: Option<String>,
    pub lane_count: usize,
    pub total_snapshot_commits: usize,
}

impl Default for CanvasScene {
    fn default() -> Self {
        Self::build(&ObserveSnapshot::default(), CanvasOrientation::Horizontal)
    }
}

impl CanvasScene {
    /// Builds a deterministic, GPUI-free canvas scene from an `ObserveSnapshot`.
    pub fn build(snapshot: &ObserveSnapshot, orientation: CanvasOrientation) -> Self {
        Self::build_filtered(
            snapshot,
            orientation,
            &CanvasFilter::unfiltered(),
            &CanvasManualOffsets::default(),
        )
    }

    /// Builds a deterministic canvas scene and applies any user-dragged elastic
    /// world-space offsets while recomputing all connected Bézier edges and wires.
    pub fn build_with_offsets(
        snapshot: &ObserveSnapshot,
        orientation: CanvasOrientation,
        offsets: &CanvasManualOffsets,
    ) -> Self {
        Self::build_filtered(snapshot, orientation, &CanvasFilter::unfiltered(), offsets)
    }

    /// Builds a deterministic canvas scene with interactive scope/depth/display
    /// filtering, linked worktree mini-hubs, and elastic manual offsets.
    pub fn build_filtered(
        snapshot: &ObserveSnapshot,
        orientation: CanvasOrientation,
        filter: &CanvasFilter,
        offsets: &CanvasManualOffsets,
    ) -> Self {
        let total_snapshot_commits = snapshot.commits.len();
        let filtered_commits = filter_snapshot_commits(snapshot, filter);
        let rows = normalize_and_graph_commits(&filtered_commits, &snapshot.current_branch);
        let lane_count = graph_lane_count(&rows);

        let mut commits = Vec::with_capacity(rows.len());
        let mut by_full_hash: HashMap<String, usize> = HashMap::with_capacity(rows.len());

        for (index, row) in rows.iter().enumerate() {
            let graph = row.graph.as_ref();
            let lane = graph.map_or(0, |g| g.lane);
            let color_spec = graph
                .map(|g| g.color.as_ref())
                .filter(|c| !c.is_empty())
                .unwrap_or_else(|| get_graph_color(lane))
                .to_string();

            let (mut node_pos, mut card_rect) =
                commit_geometry(index, lane, orientation, filter.show_commit_details);
            let parents: Vec<String> = row.parents.split_whitespace().map(str::to_string).collect();
            let is_merge = parents.len() > 1;
            let full_hash = if row.full_hash.is_empty() {
                row.hash.clone()
            } else {
                row.full_hash.clone()
            };

            if let Some(&(ox, oy)) = offsets.commits.get(&full_hash) {
                node_pos.0 += ox;
                node_pos.1 += oy;
                card_rect.x += ox;
                card_rect.y += oy;
            }

            let is_head = is_head_commit(row)
                || snapshot
                    .head_hash
                    .as_deref()
                    .is_some_and(|head| !head.is_empty() && head == full_hash);

            let refs = row
                .refs
                .iter()
                .map(|r| {
                    let kind = match r.kind {
                        RefType::Head => BranchBadgeKind::Head,
                        RefType::Local => BranchBadgeKind::LocalBranch,
                        RefType::Remote => BranchBadgeKind::RemoteBranch,
                        RefType::Tag => BranchBadgeKind::Tag,
                    };
                    BranchBadge {
                        kind,
                        label: r.name.clone(),
                        full_name: r.name.clone(),
                        is_head: r.is_head,
                        color_spec: r.color.clone(),
                    }
                })
                .collect();

            let description = row.message_body.trim().to_string();
            let description_preview = build_description_preview(&description);

            by_full_hash.insert(full_hash.clone(), index);
            commits.push(CommitCardNode {
                index,
                hash: row.hash.clone(),
                full_hash,
                title: row.message.clone(),
                description,
                description_preview,
                author: row.author.clone(),
                relative_date: row.date.clone(),
                full_date: row.full_date.clone(),
                lane,
                color_spec,
                is_head,
                is_merge,
                refs,
                node_pos,
                card_rect,
                parents,
            });
        }

        // Build corridor-routed edges connecting every commit to each visible parent.
        let active_card_height = if filter.show_commit_details {
            CARD_HEIGHT
        } else {
            COMPACT_CARD_HEIGHT
        };
        let mut edges = Vec::new();
        for node in &commits {
            for (parent_idx, parent_hash) in node.parents.iter().enumerate() {
                let Some(&target_idx) = by_full_hash.get(parent_hash) else {
                    continue;
                };
                let parent = &commits[target_idx];
                let is_merge_edge = parent_idx > 0;
                let has_manual_offset = offsets.commits.contains_key(&node.full_hash)
                    || offsets.commits.contains_key(&parent.full_hash);
                let segments = build_branch_edge_segments(
                    node.node_pos,
                    parent.node_pos,
                    orientation,
                    active_card_height,
                    has_manual_offset,
                );
                let edge_lane = if is_merge_edge {
                    parent.lane
                } else {
                    node.lane
                };
                let color_spec = if is_merge_edge {
                    parent.color_spec.clone()
                } else {
                    node.color_spec.clone()
                };
                edges.push(BranchEdge {
                    from: node.node_pos,
                    to: parent.node_pos,
                    segments,
                    lane: edge_lane,
                    color_spec,
                    from_hash: node.full_hash.clone(),
                    to_hash: parent.full_hash.clone(),
                    is_merge: is_merge_edge,
                });
            }
        }

        let head_node = commits
            .iter()
            .find(|c| c.is_head)
            .or_else(|| commits.first());
        let head_pos = head_node.map_or((0.0, 0.0), |c| c.node_pos);
        let head_hash = head_node
            .map(|c| c.full_hash.clone())
            .or_else(|| snapshot.head_hash.clone());
        let base_head_pos = head_node.map_or((0.0, 0.0), |c| {
            let (ox, oy) = offsets
                .commits
                .get(&c.full_hash)
                .copied()
                .unwrap_or((0.0, 0.0));
            (c.node_pos.0 - ox, c.node_pos.1 - oy)
        });

        let base_commit_bounds = compute_commit_bounds(&commits, offsets);
        let working_hub = layout_working_hub(
            head_pos,
            base_head_pos,
            base_commit_bounds,
            &snapshot.working_tree,
            orientation,
            filter.collapse_satellites,
            offsets,
        );
        let worktree_badges = if filter.show_worktrees {
            layout_linked_worktrees(
                &commits,
                &snapshot.worktrees,
                &working_hub,
                base_commit_bounds,
                orientation,
                offsets,
            )
        } else {
            Vec::new()
        };
        let bounds = compute_scene_bounds(&commits, &working_hub, &worktree_badges);

        Self {
            orientation,
            commits,
            edges,
            working_hub,
            worktree_badges,
            bounds,
            head_pos,
            head_hash,
            lane_count,
            total_snapshot_commits,
        }
    }

    /// Returns all commit cards intersecting `viewport` (including their dot).
    pub fn visible_commits(&self, viewport: CanvasRect) -> Vec<&CommitCardNode> {
        self.commits
            .iter()
            .filter(|node| {
                let dot_box =
                    CanvasRect::new(node.node_pos.0 - 16.0, node.node_pos.1 - 16.0, 32.0, 32.0);
                node.card_rect.intersects(&viewport) || dot_box.intersects(&viewport)
            })
            .collect()
    }

    /// Returns all branch edges whose Bézier bounding hull intersects `viewport`.
    pub fn visible_edges(&self, viewport: CanvasRect) -> Vec<&BranchEdge> {
        self.edges
            .iter()
            .filter(|edge| edge.bounds().intersects(&viewport))
            .collect()
    }

    /// Traces all ancestor commit hashes reachable from `branch_tip_hash`
    /// within the currently loaded scene.
    pub fn lineage_hashes(&self, branch_tip_hash: &str) -> HashSet<String> {
        let mut by_hash: HashMap<&str, &CommitCardNode> =
            HashMap::with_capacity(self.commits.len());
        for node in &self.commits {
            by_hash.insert(node.full_hash.as_str(), node);
        }

        let start = by_hash.get(branch_tip_hash).copied().or_else(|| {
            self.commits
                .iter()
                .find(|c| c.hash == branch_tip_hash || c.full_hash.starts_with(branch_tip_hash))
        });

        let mut visited = HashSet::new();
        let Some(start_node) = start else {
            return visited;
        };

        let mut stack = vec![start_node];
        while let Some(node) = stack.pop() {
            if !visited.insert(node.full_hash.clone()) {
                continue;
            }
            for parent_hash in &node.parents {
                if let Some(&parent) = by_hash.get(parent_hash.as_str()) {
                    stack.push(parent);
                }
            }
        }
        visited
    }

    pub fn commit_by_hash(&self, hash: &str) -> Option<&CommitCardNode> {
        self.commits
            .iter()
            .find(|c| c.full_hash == hash || c.hash == hash)
    }
}

fn normalize_and_graph_commits(commits: &[Commit], current_branch: &str) -> Vec<CommitRow> {
    let rows: Vec<CommitRow> = commits
        .iter()
        .map(|commit| {
            let raw = RawCommit {
                hash: commit.hash.clone(),
                full_hash: commit.full_hash.clone(),
                message: commit.message.clone(),
                author: commit.author.clone(),
                email: commit.email.clone(),
                date: commit.date.clone(),
                body: commit.body.clone(),
                refs: commit.refs.clone(),
                parents: commit.parents.clone(),
            };
            normalize_raw_commit(&raw, current_branch)
        })
        .collect();
    build_commit_graph(rows)
}

fn commit_geometry(
    index: usize,
    lane: usize,
    orientation: CanvasOrientation,
    show_commit_details: bool,
) -> ((f32, f32), CanvasRect) {
    let card_height = if show_commit_details {
        CARD_HEIGHT
    } else {
        COMPACT_CARD_HEIGHT
    };
    match orientation {
        CanvasOrientation::Horizontal => {
            // Newest / HEAD on the right (x = 0), older commits extending left.
            let lane_step_y = if show_commit_details {
                H_LANE_STEP_Y
            } else {
                H_LANE_STEP_Y_COMPACT
            };
            let x = -(index as f32) * H_STEP_X;
            let y = lane as f32 * lane_step_y;
            let card_rect = CanvasRect::new(
                x - CARD_WIDTH * 0.5,
                y + H_CARD_OFFSET_Y,
                CARD_WIDTH,
                card_height,
            );
            ((x, y), card_rect)
        }
        CanvasOrientation::Vertical => {
            // Newest / HEAD at the top (y = 0), older commits going downward.
            let step_y = if show_commit_details {
                V_STEP_Y
            } else {
                V_STEP_Y_COMPACT
            };
            let x = lane as f32 * V_LANE_STEP_X;
            let y = index as f32 * step_y;
            let card_rect = CanvasRect::new(
                x + V_CARD_OFFSET_X,
                y - card_height * 0.5,
                CARD_WIDTH,
                card_height,
            );
            ((x, y), card_rect)
        }
    }
}

/// Builds a smooth, card-aware corridor path from a child commit to its parent
/// so cross-lane curves transition strictly in the open space between commit
/// cards and never pass behind card corners.
fn build_branch_edge_segments(
    from: (f32, f32),
    to: (f32, f32),
    orientation: CanvasOrientation,
    card_height: f32,
    has_manual_offset: bool,
) -> Vec<EdgeSegment> {
    match orientation {
        CanvasOrientation::Vertical => {
            let dx = to.0 - from.0;
            let dy = to.1 - from.1;
            if dx.abs() < 1.0 {
                return vec![EdgeSegment::LineTo(to)];
            }
            // Route through the open horizontal corridor between commit rows
            // whenever both cards follow normal vertical ordering.
            let pad = 10.0;
            if !has_manual_offset && dy >= card_height + pad * 2.0 + 4.0 {
                let half_h = card_height * 0.5;
                let (exit_y, enter_y) = if dx > 0.0 {
                    // Branching OUT to a higher lane: clear `from`'s card bottom
                    // (`+half_h`) by `pad` before turning right.
                    let exit = from.1 + half_h + pad;
                    let enter = (exit + 22.0).min(to.1 - half_h - pad);
                    (exit, enter.max(exit + 6.0))
                } else {
                    // Converging IN to a lower lane: stay on `from`'s spine until
                    // the open corridor directly above `to`'s card top (`-half_h`).
                    let enter = to.1 - half_h - pad;
                    let exit = (enter - 22.0).max(from.1 + half_h + pad);
                    (exit.min(enter - 6.0), enter)
                };
                let span = (enter_y - exit_y).max(6.0);
                let handle = span * 0.78;
                return vec![
                    EdgeSegment::LineTo((from.0, exit_y)),
                    EdgeSegment::CubicTo {
                        to: (to.0, enter_y),
                        ctrl1: (from.0, exit_y + handle),
                        ctrl2: (to.0, enter_y - handle),
                    },
                    EdgeSegment::LineTo(to),
                ];
            }
            let handle = (dy.abs().max(48.0) * 0.45).min(160.0);
            vec![EdgeSegment::CubicTo {
                to,
                ctrl1: (from.0, from.1 + handle),
                ctrl2: (to.0, to.1 - handle),
            }]
        }
        CanvasOrientation::Horizontal => {
            let dx = from.0 - to.0;
            let dy = to.1 - from.1;
            if dy.abs() < 1.0 {
                return vec![EdgeSegment::LineTo(to)];
            }
            // Route through the open vertical corridor between commit columns.
            if !has_manual_offset && dx >= CARD_WIDTH + 28.0 {
                let (exit_x, enter_x) = if dy > 0.0 {
                    // Branching DOWN to a lower lane: clear `from`'s card left
                    // edge (`-CARD_WIDTH/2`) by 14px before curving downward.
                    let exit = from.0 - CARD_WIDTH * 0.5 - 14.0;
                    let enter = (exit - 32.0).max(to.0 + CARD_WIDTH * 0.5 + 14.0);
                    (exit, enter.min(exit - 10.0))
                } else {
                    // Converging UP to an upper lane: run straight along `from`'s
                    // lane until the open corridor just right of `to`'s card.
                    let enter = to.0 + CARD_WIDTH * 0.5 + 14.0;
                    let exit = (enter + 32.0).min(from.0 - CARD_WIDTH * 0.5 - 14.0);
                    (exit.max(enter + 10.0), enter)
                };
                let span = (exit_x - enter_x).max(10.0);
                let handle = span * 0.78;
                return vec![
                    EdgeSegment::LineTo((exit_x, from.1)),
                    EdgeSegment::CubicTo {
                        to: (enter_x, to.1),
                        ctrl1: (exit_x - handle, from.1),
                        ctrl2: (enter_x + handle, to.1),
                    },
                    EdgeSegment::LineTo(to),
                ];
            }
            let handle = (dx.abs().max(48.0) * 0.45).min(180.0);
            vec![EdgeSegment::CubicTo {
                to,
                ctrl1: (from.0 - handle, from.1),
                ctrl2: (to.0 + handle, to.1),
            }]
        }
    }
}

/// Evaluates a cubic Bézier curve at parameter `t` in `[0.0, 1.0]`.
pub fn eval_cubic_bezier(
    p0: (f32, f32),
    c1: (f32, f32),
    c2: (f32, f32),
    p3: (f32, f32),
    t: f32,
) -> (f32, f32) {
    let t = t.clamp(0.0, 1.0);
    let u = 1.0 - t;
    let tt = t * t;
    let uu = u * u;
    let uuu = uu * u;
    let ttt = tt * t;
    let x = uuu * p0.0 + 3.0 * uu * t * c1.0 + 3.0 * u * tt * c2.0 + ttt * p3.0;
    let y = uuu * p0.1 + 3.0 * uu * t * c1.1 + 3.0 * u * tt * c2.1 + ttt * p3.1;
    (x, y)
}

/// Computes the base auto-layout bounding box of all commits (excluding manual
/// drag offsets so dragging a single commit card never jolts the Working Tree).
fn compute_commit_bounds(
    commits: &[CommitCardNode],
    offsets: &CanvasManualOffsets,
) -> Option<CanvasRect> {
    let mut bounds: Option<CanvasRect> = None;
    for commit in commits {
        let (ox, oy) = offsets
            .commits
            .get(&commit.full_hash)
            .copied()
            .unwrap_or((0.0, 0.0));
        let base_pos = (commit.node_pos.0 - ox, commit.node_pos.1 - oy);
        let base_card = CanvasRect::new(
            commit.card_rect.x - ox,
            commit.card_rect.y - oy,
            commit.card_rect.width,
            commit.card_rect.height,
        );
        let dot_box = CanvasRect::new(base_pos.0 - 16.0, base_pos.1 - 16.0, 32.0, 32.0);
        let commit_box = base_card.union(&dot_box);
        bounds = Some(match bounds {
            Some(acc) => acc.union(&commit_box),
            None => commit_box,
        });
    }
    bounds
}

struct CubicBezierWire {
    start: (f32, f32),
    end: (f32, f32),
    ctrl1: (f32, f32),
    ctrl2: (f32, f32),
}

/// Computes the cleanest connection point on `hub_rect` and cubic Bézier control
/// points connecting `head_pos` to the Working Tree Hub.
fn compute_head_to_hub_wire(
    head_pos: (f32, f32),
    hub_rect: CanvasRect,
    orientation: CanvasOrientation,
    hub_has_manual_offset: bool,
) -> CubicBezierWire {
    let hub_center = hub_rect.center();

    match orientation {
        CanvasOrientation::Horizontal if !hub_has_manual_offset || hub_rect.x >= head_pos.0 => {
            let end = (hub_rect.x, hub_center.1);
            let dx = (end.0 - head_pos.0).abs().max(40.0);
            let dy = (end.1 - head_pos.1).abs();
            let handle = (dx * 0.45).min(180.0);
            // If HEAD is behind newer commits on the same horizontal lane, arch
            // gently above the lane so the live wire bridges cleanly over cards.
            let arch = if !hub_has_manual_offset && dy < 18.0 && dx > H_STEP_X * 0.9 {
                -56.0
            } else {
                0.0
            };
            CubicBezierWire {
                start: head_pos,
                end,
                ctrl1: (head_pos.0 + handle, head_pos.1 + arch),
                ctrl2: (end.0 - handle, end.1 + arch),
            }
        }
        CanvasOrientation::Vertical
            if !hub_has_manual_offset || hub_rect.bottom() <= head_pos.1 =>
        {
            let end_x = head_pos.0.clamp(hub_rect.x + 28.0, hub_rect.right() - 28.0);
            let end = (end_x, hub_rect.bottom());
            let dy = (head_pos.1 - end.1).abs().max(36.0);
            let dx = (end.0 - head_pos.0).abs();
            // If HEAD sits below newer commits on the vertical spine, sweep
            // cleanly along the left margin so the wire stays clearly legible.
            if !hub_has_manual_offset && dy > V_STEP_Y * 1.15 && dx < 42.0 {
                let swing_x = head_pos.0 - 52.0;
                CubicBezierWire {
                    start: head_pos,
                    end,
                    ctrl1: (swing_x, head_pos.1 - 32.0),
                    ctrl2: (swing_x, end.1 + 32.0),
                }
            } else {
                let handle = (dy * 0.45).min(140.0);
                CubicBezierWire {
                    start: head_pos,
                    end,
                    ctrl1: (head_pos.0, head_pos.1 - handle),
                    ctrl2: (end.0, end.1 + handle),
                }
            }
        }
        _ => {
            // Free-dragged hub on an arbitrary side of HEAD: attach to closest hub edge.
            let vx = hub_center.0 - head_pos.0;
            let vy = hub_center.1 - head_pos.1;
            if vx.abs() >= vy.abs() {
                let end = if vx >= 0.0 {
                    (hub_rect.x, hub_center.1)
                } else {
                    (hub_rect.right(), hub_center.1)
                };
                let dir = if vx >= 0.0 { 1.0 } else { -1.0 };
                let handle = ((end.0 - head_pos.0).abs() * 0.45).clamp(32.0, 180.0);
                CubicBezierWire {
                    start: head_pos,
                    end,
                    ctrl1: (head_pos.0 + dir * handle, head_pos.1),
                    ctrl2: (end.0 - dir * handle, end.1),
                }
            } else {
                let end = if vy >= 0.0 {
                    (hub_center.0, hub_rect.y)
                } else {
                    (hub_center.0, hub_rect.bottom())
                };
                let dir = if vy >= 0.0 { 1.0 } else { -1.0 };
                let handle = ((end.1 - head_pos.1).abs() * 0.45).clamp(32.0, 160.0);
                CubicBezierWire {
                    start: head_pos,
                    end,
                    ctrl1: (head_pos.0, head_pos.1 + dir * handle),
                    ctrl2: (end.0, end.1 - dir * handle),
                }
            }
        }
    }
}

fn satellite_connector_endpoints(
    hub_rect: CanvasRect,
    sat_rect: CanvasRect,
) -> ((f32, f32), (f32, f32)) {
    let hub_c = hub_rect.center();
    let sat_c = sat_rect.center();
    if sat_c.0 >= hub_c.0 {
        ((hub_rect.right(), hub_c.1), (sat_rect.x, sat_c.1))
    } else {
        ((hub_rect.x, hub_c.1), (sat_rect.right(), sat_c.1))
    }
}

fn layout_working_hub(
    head_pos: (f32, f32),
    base_head_pos: (f32, f32),
    base_commit_bounds: Option<CanvasRect>,
    working_tree: &mergeon_observe::WorkingTreeSnapshot,
    orientation: CanvasOrientation,
    collapse_satellites: bool,
    offsets: &CanvasManualOffsets,
) -> WorkingHubLayout {
    let use_scrollable_list =
        !collapse_satellites && working_tree.files.len() >= SCROLLABLE_FILES_THRESHOLD;
    let visible_count = if collapse_satellites || use_scrollable_list {
        0
    } else {
        working_tree.files.len().min(MAX_VISIBLE_SATELLITES)
    };
    let overflow_count = if collapse_satellites || use_scrollable_list {
        0
    } else {
        working_tree
            .files
            .len()
            .saturating_sub(MAX_VISIBLE_SATELLITES)
    };

    let cols = if visible_count > 7 { 2 } else { 1 };
    let rows_per_col = if cols == 2 {
        visible_count.div_ceil(2)
    } else {
        visible_count
    };

    let step_y = SATELLITE_HEIGHT + SATELLITE_GAP_Y;
    let total_col_height = if rows_per_col == 0 {
        0.0
    } else {
        rows_per_col as f32 * SATELLITE_HEIGHT
            + (rows_per_col.saturating_sub(1)) as f32 * SATELLITE_GAP_Y
    };
    let overflow_height_with_gap = if overflow_count > 0 {
        4.0 + OVERFLOW_HEIGHT
    } else {
        0.0
    };
    let sat_block_height = if use_scrollable_list {
        FILE_LIST_CARD_HEIGHT
    } else {
        total_col_height + overflow_height_with_gap
    };

    // Position the Working Changes Hub and its file satellites (or scrollable
    // Changed Files card) in a strictly collision-free zone outside all commits.
    let (mut hub_rect, sat_origin_x_base, sat_start_y_base) = match orientation {
        CanvasOrientation::Horizontal => {
            // All commits extend left (`x <= commit_bounds.right()`). Place the
            // Working Changes Hub and files strictly to the right of all commits.
            let safe_hub_x = base_commit_bounds
                .map_or(base_head_pos.0 + 216.0, |b| b.right() + 76.0)
                .max(base_head_pos.0 + 216.0);
            let hub_y = base_head_pos.1;
            let rect = CanvasRect::new(safe_hub_x, hub_y - HUB_HEIGHT * 0.5, HUB_WIDTH, HUB_HEIGHT);
            (rect, rect.right() + 66.0, hub_y - sat_block_height * 0.5)
        }
        CanvasOrientation::Vertical => {
            // All commits flow downward (`y >= commit_bounds.y`). Reserve an open
            // sky strictly above `commit_bounds.y - HUB_CLEARANCE` so neither the
            // Hub nor any file cards can ever overlap Lane 0 / Lane 1+ cards.
            let ceiling_y =
                base_commit_bounds.map_or(base_head_pos.1 - HUB_CLEARANCE, |b| b.y - HUB_CLEARANCE);
            let cluster_height = HUB_HEIGHT.max(sat_block_height);
            let cluster_center_y = ceiling_y - cluster_height * 0.5;
            let hub_x = base_commit_bounds
                .map_or(base_head_pos.0 - 18.0, |b| b.x.min(base_head_pos.0 - 18.0));
            let rect = CanvasRect::new(
                hub_x,
                cluster_center_y - HUB_HEIGHT * 0.5,
                HUB_WIDTH,
                HUB_HEIGHT,
            );
            (
                rect,
                rect.right() + 66.0,
                cluster_center_y - sat_block_height * 0.5,
            )
        }
    };

    // Apply manual drag offset to the Working Changes cluster.
    let (hub_dx, hub_dy) = offsets.hub;
    hub_rect.x += hub_dx;
    hub_rect.y += hub_dy;

    let hub_has_manual_offset =
        hub_dx.abs() >= 0.01 || hub_dy.abs() >= 0.01 || !offsets.commits.is_empty();
    let wire = compute_head_to_hub_wire(head_pos, hub_rect, orientation, hub_has_manual_offset);
    let wire_from_head = (wire.start, wire.end);
    let wire_ctrl1 = wire.ctrl1;
    let wire_ctrl2 = wire.ctrl2;
    let hub_pos = wire.end;

    let mut satellites = Vec::with_capacity(visible_count);
    for (idx, file) in working_tree.files.iter().take(visible_count).enumerate() {
        let (col, row) = if cols == 2 {
            (idx / rows_per_col, idx % rows_per_col)
        } else {
            (0, idx)
        };
        let (sat_dx, sat_dy) = offsets
            .satellites
            .get(&file.path)
            .copied()
            .unwrap_or((0.0, 0.0));
        let x = sat_origin_x_base
            + col as f32 * (SATELLITE_WIDTH + SATELLITE_COL_GAP_X)
            + hub_dx
            + sat_dx;
        let y = sat_start_y_base + row as f32 * step_y + hub_dy + sat_dy;
        let rect = CanvasRect::new(x, y, SATELLITE_WIDTH, SATELLITE_HEIGHT);
        let (hub_exit, anchor) = satellite_connector_endpoints(hub_rect, rect);
        satellites.push(build_satellite_node(file, rect, anchor, hub_exit));
    }

    let overflow_rect = if overflow_count > 0 {
        let y = sat_start_y_base + rows_per_col as f32 * step_y + 4.0 + hub_dy;
        Some(CanvasRect::new(
            sat_origin_x_base + hub_dx,
            y,
            SATELLITE_WIDTH,
            OVERFLOW_HEIGHT,
        ))
    } else {
        None
    };

    let (file_list_rect, file_list_hub_exit, file_list_anchor) = if use_scrollable_list {
        let (fl_dx, fl_dy) = offsets.file_list;
        let rect = CanvasRect::new(
            sat_origin_x_base + hub_dx + fl_dx,
            sat_start_y_base + hub_dy + fl_dy,
            FILE_LIST_CARD_WIDTH,
            FILE_LIST_CARD_HEIGHT,
        );
        let (exit, anchor) = satellite_connector_endpoints(hub_rect, rect);
        (Some(rect), Some(exit), Some(anchor))
    } else {
        (None, None, None)
    };

    WorkingHubLayout {
        hub_pos,
        hub_rect,
        wire_from_head,
        wire_ctrl1,
        wire_ctrl2,
        satellites,
        overflow_count,
        overflow_rect,
        file_list_rect,
        file_list_anchor,
        file_list_hub_exit,
        total_files: working_tree.files.len(),
        total_additions: working_tree.total_additions,
        total_deletions: working_tree.total_deletions,
        staged_count: working_tree.staged_count,
        unstaged_count: working_tree.unstaged_count,
    }
}

fn build_satellite_node(
    file: &WorkingFileEntry,
    rect: CanvasRect,
    anchor: (f32, f32),
    hub_exit: (f32, f32),
) -> FileSatelliteNode {
    let (dir_prefix, basename) = split_path(&file.path);
    FileSatelliteNode {
        path: file.path.clone(),
        basename,
        dir_prefix,
        status: file.status.clone(),
        staged: file.staged,
        unstaged: file.unstaged,
        untracked: file.untracked,
        additions: file.additions,
        deletions: file.deletions,
        rect,
        anchor,
        hub_exit,
    }
}

pub fn split_path(path: &str) -> (String, String) {
    match path.rfind('/') {
        Some(idx) => (path[..=idx].to_string(), path[idx + 1..].to_string()),
        None => (String::new(), path.to_string()),
    }
}

/// Compacts a long directory prefix by preserving the rightmost distinguishing
/// path segments (`…/mergeon-view-home/src/`) instead of truncating the tail.
pub fn compact_dir_prefix(dir_prefix: &str, max_chars: usize) -> String {
    if dir_prefix.chars().count() <= max_chars || max_chars < 4 {
        return dir_prefix.to_string();
    }
    let segments: Vec<&str> = dir_prefix
        .trim_end_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    if segments.is_empty() {
        return dir_prefix.to_string();
    }
    let mut kept: Vec<&str> = Vec::new();
    // Reserve 2 chars for `…/` and 1 char for trailing `/`.
    let mut used = 3usize;
    for seg in segments.iter().rev() {
        let seg_len = seg.chars().count();
        let extra = if kept.is_empty() {
            seg_len
        } else {
            seg_len + 1
        };
        if used + extra > max_chars && !kept.is_empty() {
            break;
        }
        kept.push(seg);
        used += extra;
    }
    kept.reverse();
    let joined = kept.join("/");
    let candidate = format!("…/{joined}/");
    if candidate.chars().count() <= max_chars {
        candidate
    } else {
        let tail_len = max_chars.saturating_sub(1);
        let tail: String = dir_prefix
            .chars()
            .rev()
            .take(tail_len)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        format!("…{tail}")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ParsedRef {
    Head,
    Local(String),
    Remote(String),
    Tag(String),
}

fn parse_commit_ref_tokens(raw_refs: &str) -> Vec<ParsedRef> {
    let mut out = Vec::new();
    for part in raw_refs.split(',') {
        let token = part.trim();
        if token.is_empty() {
            continue;
        }
        if token == "HEAD" {
            out.push(ParsedRef::Head);
            continue;
        }
        if let Some(target) = token.strip_prefix("HEAD -> ") {
            out.push(ParsedRef::Head);
            let target = target.trim();
            if let Some(local) = target.strip_prefix("refs/heads/") {
                out.push(ParsedRef::Local(local.to_string()));
            } else if !target.is_empty() {
                out.push(ParsedRef::Local(target.to_string()));
            }
            continue;
        }
        if let Some(tag) = token.strip_prefix("tag: ") {
            let name = tag.trim().strip_prefix("refs/tags/").unwrap_or(tag.trim());
            if !name.is_empty() {
                out.push(ParsedRef::Tag(name.to_string()));
            }
            continue;
        }
        if let Some(local) = token.strip_prefix("refs/heads/") {
            out.push(ParsedRef::Local(local.to_string()));
        } else if let Some(remote) = token.strip_prefix("refs/remotes/") {
            out.push(ParsedRef::Remote(remote.to_string()));
        } else if let Some(tag) = token.strip_prefix("refs/tags/") {
            out.push(ParsedRef::Tag(tag.to_string()));
        }
    }
    out
}

fn collect_ancestors(
    commits: &[Commit],
    by_hash: &HashMap<&str, usize>,
    seeds: &[String],
) -> HashSet<String> {
    let mut visited = HashSet::new();
    let mut stack: Vec<String> = seeds.to_vec();
    while let Some(hash) = stack.pop() {
        let Some(&idx) = by_hash.get(hash.as_str()) else {
            continue;
        };
        let commit = &commits[idx];
        let full = if commit.full_hash.is_empty() {
            commit.hash.clone()
        } else {
            commit.full_hash.clone()
        };
        if !visited.insert(full) {
            continue;
        }
        for parent in commit.parents.split_whitespace() {
            if !parent.is_empty() {
                stack.push(parent.to_string());
            }
        }
    }
    visited
}

fn commit_full_id(commit: &Commit) -> &str {
    if commit.full_hash.is_empty() {
        commit.hash.as_str()
    } else {
        commit.full_hash.as_str()
    }
}

/// Filters `snapshot.commits` according to `CanvasFilter` (scope, remote-only
/// suppression, and history depth) while preserving chronological/graph order.
pub fn filter_snapshot_commits(snapshot: &ObserveSnapshot, filter: &CanvasFilter) -> Vec<Commit> {
    if snapshot.commits.is_empty() {
        return Vec::new();
    }

    let mut by_hash: HashMap<&str, usize> = HashMap::with_capacity(snapshot.commits.len());
    let mut local_branch_tips: HashMap<String, String> = HashMap::new();
    let mut remote_branch_tips: HashMap<String, String> = HashMap::new();
    let mut detected_head: Option<String> = None;

    for (idx, commit) in snapshot.commits.iter().enumerate() {
        let id = commit_full_id(commit);
        by_hash.insert(id, idx);
        if !commit.hash.is_empty() {
            by_hash.entry(commit.hash.as_str()).or_insert(idx);
        }
        for token in parse_commit_ref_tokens(&commit.refs) {
            match token {
                ParsedRef::Head => {
                    detected_head.get_or_insert_with(|| id.to_string());
                }
                ParsedRef::Local(name) => {
                    local_branch_tips
                        .entry(name)
                        .or_insert_with(|| id.to_string());
                }
                ParsedRef::Remote(name) => {
                    remote_branch_tips
                        .entry(name)
                        .or_insert_with(|| id.to_string());
                }
                ParsedRef::Tag(_) => {}
            }
        }
    }

    let head_hash = detected_head
        .or_else(|| {
            snapshot.head_hash.as_deref().and_then(|h| {
                by_hash
                    .get(h)
                    .map(|&idx| commit_full_id(&snapshot.commits[idx]).to_string())
            })
        })
        .or_else(|| {
            snapshot
                .commits
                .first()
                .map(|c| commit_full_id(c).to_string())
        });

    let worktree_tips: Vec<String> = snapshot
        .worktrees
        .iter()
        .filter_map(|wt| {
            wt.head_hash
                .as_deref()
                .and_then(|h| {
                    by_hash
                        .get(h)
                        .map(|&idx| commit_full_id(&snapshot.commits[idx]).to_string())
                })
                .or_else(|| {
                    wt.branch
                        .as_deref()
                        .and_then(|b| local_branch_tips.get(b).cloned())
                })
        })
        .collect();

    // Step 1: Resolve allowed commit hashes for `hide_remote_only`.
    let allowed_after_remote_filter: Option<HashSet<String>> = if filter.hide_remote_only {
        let mut seeds: Vec<String> = local_branch_tips.values().cloned().collect();
        if let Some(h) = &head_hash {
            seeds.push(h.clone());
        }
        seeds.extend(worktree_tips.iter().cloned());
        if seeds.is_empty() {
            None
        } else {
            Some(collect_ancestors(&snapshot.commits, &by_hash, &seeds))
        }
    } else {
        None
    };

    // Helper to resolve a branch tip by local name or matching `origin/<name>`.
    let resolve_branch_tip = |name: &str| -> Option<String> {
        local_branch_tips
            .get(name)
            .cloned()
            .or_else(|| remote_branch_tips.get(&format!("origin/{name}")).cloned())
    };

    // Step 2: Resolve allowed commit hashes for `filter.scope`.
    let scope_allowed: Option<HashSet<String>> = match &filter.scope {
        CanvasScope::AllBranches => None,
        CanvasScope::CurrentBranch => head_hash
            .as_ref()
            .map(|h| collect_ancestors(&snapshot.commits, &by_hash, std::slice::from_ref(h))),
        CanvasScope::ActiveWorktrees => {
            let mut seeds = worktree_tips.clone();
            if let Some(h) = &head_hash {
                seeds.push(h.clone());
            }
            if seeds.is_empty() {
                None
            } else {
                Some(collect_ancestors(&snapshot.commits, &by_hash, &seeds))
            }
        }
        CanvasScope::BranchAndDerived { .. } => {
            let base_name = filter.resolved_base_branch(snapshot);
            let base_tip = base_name
                .as_deref()
                .and_then(resolve_branch_tip)
                .or_else(|| head_hash.clone());
            if let Some(base_hash) = base_tip {
                let mut seeds = vec![base_hash.clone()];
                // Include every local branch, HEAD, and active worktree that
                // genuinely derives from `base_hash` (i.e. `base_hash` is an
                // ancestor of that tip, not merely sharing an old root commit).
                let mut candidate_tips: Vec<String> = local_branch_tips.values().cloned().collect();
                if let Some(h) = &head_hash {
                    candidate_tips.push(h.clone());
                }
                candidate_tips.extend(worktree_tips.iter().cloned());
                for tip in candidate_tips {
                    let lineage =
                        collect_ancestors(&snapshot.commits, &by_hash, std::slice::from_ref(&tip));
                    if lineage.contains(&base_hash) {
                        seeds.push(tip);
                    }
                }
                Some(collect_ancestors(&snapshot.commits, &by_hash, &seeds))
            } else {
                None
            }
        }
    };

    // Combine Step 1 and Step 2 in original snapshot order.
    let mut scoped: Vec<Commit> = snapshot
        .commits
        .iter()
        .filter(|commit| {
            let id = commit_full_id(commit);
            let ok_remote = allowed_after_remote_filter
                .as_ref()
                .is_none_or(|set| set.contains(id));
            let ok_scope = scope_allowed.as_ref().is_none_or(|set| set.contains(id));
            ok_remote && ok_scope
        })
        .cloned()
        .collect();

    if scoped.is_empty() {
        return snapshot.commits.iter().take(1).cloned().collect();
    }

    // Step 3: Apply history depth limit.
    match filter.depth {
        CanvasDepth::Count(limit) => {
            if limit == usize::MAX || scoped.len() <= limit {
                return scoped;
            }
            let effective = limit.max(1);
            let head_in_tail = head_hash.as_deref().and_then(|h| {
                scoped
                    .iter()
                    .position(|c| commit_full_id(c) == h)
                    .filter(|&pos| pos >= effective)
            });
            if let Some(head_pos) = head_in_tail {
                let head_commit = scoped.remove(head_pos);
                scoped.truncate(effective.saturating_sub(1));
                scoped.push(head_commit);
                // Re-sort by original snapshot index so graph order stays valid.
                let order: HashMap<&str, usize> = snapshot
                    .commits
                    .iter()
                    .enumerate()
                    .map(|(i, c)| (commit_full_id(c), i))
                    .collect();
                scoped.sort_by_key(|c| order.get(commit_full_id(c)).copied().unwrap_or(usize::MAX));
            } else {
                scoped.truncate(effective);
            }
            scoped
        }
        CanvasDepth::SinceBase => {
            // Find a base branch (preferring a branch distinct from current_branch
            // if available, e.g., `main` while working on `feature/*`).
            let explicit_base = match &filter.scope {
                CanvasScope::BranchAndDerived { base_branch } => base_branch.clone(),
                _ => None,
            };
            let base_tip = explicit_base
                .as_deref()
                .and_then(resolve_branch_tip)
                .or_else(|| {
                    ["main", "master", "develop", "dev"]
                        .into_iter()
                        .filter(|&b| b != snapshot.current_branch)
                        .find_map(resolve_branch_tip)
                })
                .or_else(|| {
                    filter
                        .resolved_base_branch(snapshot)
                        .as_deref()
                        .and_then(resolve_branch_tip)
                });

            let Some(base_hash) = base_tip else {
                scoped.truncate(12);
                return scoped;
            };
            let base_ancestors = collect_ancestors(
                &snapshot.commits,
                &by_hash,
                std::slice::from_ref(&base_hash),
            );
            let ahead_count = scoped
                .iter()
                .filter(|c| !base_ancestors.contains(commit_full_id(c)))
                .count();
            if ahead_count == 0 {
                scoped.truncate(10);
                return scoped;
            }

            // Keep all commits ahead of base + up to 3 base context commits (starting
            // at the merge-base / base tip so the fork point is clearly visible).
            let mut kept = Vec::new();
            let mut base_context_kept = 0usize;
            for commit in scoped {
                let id = commit_full_id(&commit);
                if !base_ancestors.contains(id) {
                    kept.push(commit);
                } else if base_context_kept < 3 {
                    base_context_kept += 1;
                    kept.push(commit);
                }
            }
            kept
        }
    }
}

/// Positions linked (non-current) active git worktrees in a strictly
/// collision-free wing connected to each worktree's checked-out commit.
fn layout_linked_worktrees(
    commits: &[CommitCardNode],
    worktrees: &[ObservedWorktree],
    working_hub: &WorkingHubLayout,
    base_commit_bounds: Option<CanvasRect>,
    orientation: CanvasOrientation,
    offsets: &CanvasManualOffsets,
) -> Vec<WorktreeBadgeNode> {
    let mut matched: Vec<(&ObservedWorktree, &CommitCardNode)> = Vec::new();
    for wt in worktrees {
        if wt.is_current {
            continue;
        }
        let target = wt
            .head_hash
            .as_deref()
            .and_then(|h| {
                commits
                    .iter()
                    .find(|c| c.full_hash == h || c.hash == h || c.full_hash.starts_with(h))
            })
            .or_else(|| {
                wt.branch.as_deref().and_then(|branch| {
                    commits.iter().find(|c| {
                        c.refs.iter().any(|r| {
                            r.kind == BranchBadgeKind::LocalBranch && r.full_name == branch
                        })
                    })
                })
            });
        if let Some(commit) = target {
            matched.push((wt, commit));
        }
    }

    if matched.is_empty() {
        return Vec::new();
    }

    // Sort top-to-bottom by target commit position so wires avoid crossing.
    matched.sort_by(|a, b| {
        a.1.node_pos
            .1
            .partial_cmp(&b.1.node_pos.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| {
                a.1.node_pos
                    .0
                    .partial_cmp(&b.1.node_pos.0)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
    });

    let mut badges = Vec::with_capacity(matched.len());
    match orientation {
        CanvasOrientation::Vertical => {
            let min_commit_x = base_commit_bounds.map_or(0.0, |b| b.x);
            let min_commit_y = base_commit_bounds.map_or(0.0, |b| b.y);
            let badge_x = min_commit_x - WORKTREE_BADGE_WIDTH - 64.0;
            let mut next_min_y = min_commit_y;

            for (wt, commit) in matched {
                let desired_y = commit.node_pos.1 - WORKTREE_BADGE_HEIGHT * 0.5;
                let y = desired_y.max(next_min_y);
                next_min_y = y + WORKTREE_BADGE_HEIGHT + WORKTREE_BADGE_GAP;
                let (wt_dx, wt_dy) = offsets
                    .worktrees
                    .get(&wt.path)
                    .copied()
                    .unwrap_or((0.0, 0.0));
                let rect = CanvasRect::new(
                    badge_x + wt_dx,
                    y + wt_dy,
                    WORKTREE_BADGE_WIDTH,
                    WORKTREE_BADGE_HEIGHT,
                );
                let start = commit.node_pos;
                let end = if rect.center().0 <= start.0 {
                    (rect.right(), rect.center().1)
                } else {
                    (rect.x, rect.center().1)
                };
                let dx = (start.0 - end.0).abs().max(36.0);
                let handle = (dx * 0.45).min(120.0);
                let dir = if end.0 <= start.0 { -1.0 } else { 1.0 };
                badges.push(WorktreeBadgeNode {
                    name: wt.name.clone(),
                    path: wt.path.clone(),
                    branch: wt.branch.clone(),
                    head_hash: commit.full_hash.clone(),
                    dirty_files: wt.dirty_files,
                    additions: wt.additions,
                    deletions: wt.deletions,
                    rect,
                    wire_from_commit: (start, end),
                    wire_ctrl1: (start.0 + dir * handle, start.1),
                    wire_ctrl2: (end.0 - dir * handle, end.1),
                });
            }
        }
        CanvasOrientation::Horizontal => {
            // Place linked worktrees cleanly in the right-hand open column below
            // the Working Changes Hub and any expanded file cards.
            let mut cluster_bottom = working_hub.hub_rect.bottom();
            for sat in &working_hub.satellites {
                cluster_bottom = cluster_bottom.max(sat.rect.bottom());
            }
            if let Some(overflow) = working_hub.overflow_rect {
                cluster_bottom = cluster_bottom.max(overflow.bottom());
            }
            if let Some(file_list) = working_hub.file_list_rect {
                cluster_bottom = cluster_bottom.max(file_list.bottom());
            }
            let badge_x = working_hub.hub_rect.x;
            let mut next_y = cluster_bottom + 28.0;

            for (wt, commit) in matched {
                let y = next_y;
                next_y = y + WORKTREE_BADGE_HEIGHT + WORKTREE_BADGE_GAP;
                let (wt_dx, wt_dy) = offsets
                    .worktrees
                    .get(&wt.path)
                    .copied()
                    .unwrap_or((0.0, 0.0));
                let rect = CanvasRect::new(
                    badge_x + wt_dx,
                    y + wt_dy,
                    WORKTREE_BADGE_WIDTH,
                    WORKTREE_BADGE_HEIGHT,
                );
                let start = commit.node_pos;
                let end = if rect.center().0 >= start.0 {
                    (rect.x, rect.center().1)
                } else {
                    (rect.right(), rect.center().1)
                };
                let dx = (end.0 - start.0).abs().max(40.0);
                let handle = (dx * 0.45).min(180.0);
                let dir = if end.0 >= start.0 { 1.0 } else { -1.0 };
                badges.push(WorktreeBadgeNode {
                    name: wt.name.clone(),
                    path: wt.path.clone(),
                    branch: wt.branch.clone(),
                    head_hash: commit.full_hash.clone(),
                    dirty_files: wt.dirty_files,
                    additions: wt.additions,
                    deletions: wt.deletions,
                    rect,
                    wire_from_commit: (start, end),
                    wire_ctrl1: (start.0 + dir * handle, start.1),
                    wire_ctrl2: (end.0 - dir * handle, end.1),
                });
            }
        }
    }

    badges
}

fn compute_scene_bounds(
    commits: &[CommitCardNode],
    hub: &WorkingHubLayout,
    worktree_badges: &[WorktreeBadgeNode],
) -> CanvasRect {
    let mut bounds = hub.hub_rect;
    for sat in &hub.satellites {
        bounds = bounds.union(&sat.rect);
    }
    if let Some(overflow) = &hub.overflow_rect {
        bounds = bounds.union(overflow);
    }
    if let Some(file_list) = &hub.file_list_rect {
        bounds = bounds.union(file_list);
    }
    for wt in worktree_badges {
        bounds = bounds.union(&wt.rect);
    }
    for commit in commits {
        let dot_box = CanvasRect::new(
            commit.node_pos.0 - 12.0,
            commit.node_pos.1 - 12.0,
            24.0,
            24.0,
        );
        bounds = bounds.union(&dot_box).union(&commit.card_rect);
    }
    bounds.expanded(80.0)
}

/// Chooses the clearest `(primary_title, secondary_subtitle)` for a linked git
/// worktree mini-hub. When the directory name looks like an auto-generated ID
/// (e.g. `t3-1889672b-d079b1659f5b5fa8`), promote the branch name as primary title.
pub fn worktree_display_labels(name: &str, branch: Option<&str>) -> (String, String) {
    let looks_autogenerated = (name.starts_with("t3-") && name.len() >= 14)
        || (name.len() >= 20 && name.bytes().filter(|b| b.is_ascii_hexdigit()).count() >= 14);
    match branch.filter(|b| !b.is_empty()) {
        Some(branch_name) if looks_autogenerated => (branch_name.to_string(), name.to_string()),
        Some(branch_name) => (name.to_string(), branch_name.to_string()),
        None => (name.to_string(), "detached".to_string()),
    }
}

/// Builds a concise ~2-line preview from a commit's trimmed body.
pub fn build_description_preview(description: &str) -> String {
    let mut lines: Vec<&str> = description
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .take(2)
        .collect();
    if lines.is_empty() {
        return String::new();
    }
    let has_more_lines = description
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .count()
        > 2;

    let mut preview = lines.remove(0).to_string();
    if let Some(second) = lines.into_iter().next() {
        preview.push('\n');
        preview.push_str(second);
    }

    const MAX_CHARS: usize = 120;
    if preview.chars().count() > MAX_CHARS {
        let truncated: String = preview.chars().take(MAX_CHARS - 1).collect();
        format!("{}…", truncated.trim_end())
    } else if has_more_lines {
        format!("{preview}…")
    } else {
        preview
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mergeon_git_query::BranchesOverview;
    use mergeon_observe::WorkingTreeSnapshot;

    fn sample_commit(hash: &str, message: &str, body: &str, refs: &str, parents: &str) -> Commit {
        Commit {
            hash: hash.chars().take(7).collect(),
            full_hash: hash.to_string(),
            message: message.to_string(),
            author: "Alice".to_string(),
            email: "alice@example.com".to_string(),
            date: "2026-10-01T12:00:00Z".to_string(),
            body: body.to_string(),
            refs: refs.to_string(),
            parents: parents.to_string(),
        }
    }

    fn sample_file(path: &str, status: &str, add: u64, del: u64) -> WorkingFileEntry {
        WorkingFileEntry {
            path: path.to_string(),
            status: status.to_string(),
            staged: false,
            unstaged: true,
            untracked: status == "?",
            additions: add,
            deletions: del,
            staged_additions: 0,
            staged_deletions: 0,
            unstaged_additions: add,
            unstaged_deletions: del,
        }
    }

    #[test]
    fn horizontal_layout_places_head_on_right_and_hub_further_right() {
        let snapshot = ObserveSnapshot {
            repo_name: "demo".into(),
            repo_path: "/tmp/demo".into(),
            current_branch: "main".into(),
            head_hash: Some("c3000000".into()),
            branches: BranchesOverview::default(),
            commits: vec![
                sample_commit(
                    "c3000000",
                    "feat: live canvas",
                    "Line one of body\nLine two of body\nLine three hidden in preview",
                    "HEAD -> refs/heads/main, refs/tags/v0.1",
                    "c2000000 c_feat00",
                ),
                sample_commit(
                    "c_feat00",
                    "feat: side branch",
                    "",
                    "refs/heads/feat",
                    "c1000000",
                ),
                sample_commit("c2000000", "fix: core", "", "", "c1000000"),
                sample_commit("c1000000", "chore: init", "", "", ""),
            ],
            working_tree: WorkingTreeSnapshot {
                files: vec![sample_file("src/canvas.rs", "M", 42, 7)],
                total_additions: 42,
                total_deletions: 7,
                staged_count: 0,
                unstaged_count: 1,
            },
            worktrees: Vec::new(),
            timestamp_ms: 1000,
            agents: Vec::new(),
        };

        let scene = CanvasScene::build(&snapshot, CanvasOrientation::Horizontal);
        assert_eq!(scene.commits.len(), 4);
        assert!(scene.commits[0].is_head);
        assert!(scene.commits[0].is_merge);
        assert_eq!(
            scene.commits[0].description,
            "Line one of body\nLine two of body\nLine three hidden in preview"
        );
        assert_eq!(
            scene.commits[0].description_preview,
            "Line one of body\nLine two of body…"
        );
        assert!(scene.commits[0].node_pos.0 > scene.commits[3].node_pos.0);
        assert!(scene.working_hub.hub_rect.x > scene.head_pos.0);
        assert_eq!(scene.working_hub.satellites.len(), 1);
        assert_eq!(scene.working_hub.satellites[0].basename, "canvas.rs");
        assert_eq!(scene.working_hub.satellites[0].dir_prefix, "src/");
        // c3->c2, c3->c_feat, c_feat->c1, c2->c1 = 4 edges
        assert_eq!(scene.edges.len(), 4);
    }

    #[test]
    fn vertical_layout_places_hub_above_head_and_commits_top_to_bottom() {
        let snapshot = ObserveSnapshot {
            current_branch: "main".into(),
            head_hash: Some("c2".into()),
            commits: vec![
                sample_commit("c2", "second", "", "HEAD -> refs/heads/main", "c1"),
                sample_commit("c1", "first", "", "", ""),
            ],
            ..Default::default()
        };

        let scene = CanvasScene::build(&snapshot, CanvasOrientation::Vertical);
        assert!(scene.commits[0].node_pos.1 < scene.commits[1].node_pos.1);
        assert!(scene.working_hub.hub_rect.bottom() < scene.head_pos.1);
    }

    #[test]
    fn lineage_hashes_traces_ancestors_without_unrelated_branches() {
        let snapshot = ObserveSnapshot {
            current_branch: "main".into(),
            head_hash: Some("m2".into()),
            commits: vec![
                sample_commit("f1", "feature tip", "", "refs/heads/feat", "base"),
                sample_commit("m2", "main tip", "", "HEAD -> refs/heads/main", "m1"),
                sample_commit("m1", "main mid", "", "", "base"),
                sample_commit("base", "root", "", "", ""),
            ],
            ..Default::default()
        };

        let scene = CanvasScene::build(&snapshot, CanvasOrientation::Horizontal);
        let feat_lineage = scene.lineage_hashes("f1");
        assert!(feat_lineage.contains("f1"));
        assert!(feat_lineage.contains("base"));
        assert!(!feat_lineage.contains("m2"));
        assert!(!feat_lineage.contains("m1"));
    }

    #[test]
    fn six_or_more_dirty_files_switch_to_scrollable_file_list_card() {
        let five_files: Vec<WorkingFileEntry> = (0..5)
            .map(|i| sample_file(&format!("src/file_{i:02}.rs"), "M", 10 + i as u64, 2))
            .collect();
        let snap5 = ObserveSnapshot {
            working_tree: WorkingTreeSnapshot {
                files: five_files,
                total_additions: 60,
                total_deletions: 10,
                staged_count: 0,
                unstaged_count: 5,
            },
            ..Default::default()
        };
        let scene5 = CanvasScene::build(&snap5, CanvasOrientation::Vertical);
        assert_eq!(scene5.working_hub.satellites.len(), 5);
        assert!(scene5.working_hub.file_list_rect.is_none());

        let twenty_files: Vec<WorkingFileEntry> = (0..20)
            .map(|i| sample_file(&format!("src/file_{i:02}.rs"), "M", 10 + i as u64, 2))
            .collect();
        let snap20 = ObserveSnapshot {
            working_tree: WorkingTreeSnapshot {
                files: twenty_files,
                total_additions: 390,
                total_deletions: 40,
                staged_count: 0,
                unstaged_count: 20,
            },
            ..Default::default()
        };
        let scene20 = CanvasScene::build(&snap20, CanvasOrientation::Horizontal);
        assert!(scene20.working_hub.satellites.is_empty());
        assert_eq!(scene20.working_hub.overflow_count, 0);
        assert!(scene20.working_hub.file_list_rect.is_some());
        assert_eq!(scene20.working_hub.total_files, 20);
    }

    #[test]
    fn viewport_culling_filters_offscreen_commits_and_edges() {
        let commits: Vec<Commit> = (0..10)
            .map(|i| {
                let hash = format!("c{i:07}");
                let parent = if i + 1 < 10 {
                    format!("c{:07}", i + 1)
                } else {
                    String::new()
                };
                sample_commit(&hash, &format!("commit {i}"), "", "", &parent)
            })
            .collect();
        let snapshot = ObserveSnapshot {
            commits,
            ..Default::default()
        };
        let scene = CanvasScene::build(&snapshot, CanvasOrientation::Horizontal);
        let small_viewport = CanvasRect::new(-180.0, -80.0, 360.0, 260.0);
        let visible = scene.visible_commits(small_viewport);
        assert!(!visible.is_empty());
        assert!(visible.len() < scene.commits.len());

        let visible_edges = scene.visible_edges(small_viewport);
        assert!(!visible_edges.is_empty());
        assert!(visible_edges.len() < scene.edges.len());
    }

    #[test]
    fn empty_repository_snapshot_produces_valid_scene_and_bounds() {
        let scene = CanvasScene::build(&ObserveSnapshot::default(), CanvasOrientation::Horizontal);
        assert!(scene.commits.is_empty());
        assert!(scene.edges.is_empty());
        assert_eq!(scene.head_pos, (0.0, 0.0));
        assert!(scene.working_hub.is_clean());
        assert!(scene.bounds.width > 0.0 && scene.bounds.height > 0.0);
    }

    #[test]
    fn rect_intersection_and_description_preview_handle_edge_cases() {
        let a = CanvasRect::new(0.0, 0.0, 100.0, 50.0);
        let b = CanvasRect::new(90.0, 40.0, 50.0, 50.0);
        let c = CanvasRect::new(150.0, 0.0, 20.0, 20.0);
        assert!(a.intersects(&b));
        assert!(!a.intersects(&c));

        assert_eq!(build_description_preview("   \n  "), "");
        assert_eq!(build_description_preview("Single line"), "Single line");
        let long = "a".repeat(200);
        let preview = build_description_preview(&long);
        assert!(preview.ends_with('…'));
        assert!(preview.chars().count() <= 120);
    }

    fn assert_zero_scene_overlaps(scene: &CanvasScene) {
        let mut labeled: Vec<(String, CanvasRect)> = Vec::new();
        for c in &scene.commits {
            labeled.push((format!("commit:{}", c.hash), c.card_rect));
        }
        labeled.push(("working_hub".to_string(), scene.working_hub.hub_rect));
        for sat in &scene.working_hub.satellites {
            labeled.push((format!("sat:{}", sat.path), sat.rect));
        }
        if let Some(overflow) = scene.working_hub.overflow_rect {
            labeled.push(("overflow".to_string(), overflow));
        }
        if let Some(file_list) = scene.working_hub.file_list_rect {
            labeled.push(("file_list".to_string(), file_list));
        }
        for wt in &scene.worktree_badges {
            labeled.push((format!("wt:{}", wt.name), wt.rect));
        }
        for i in 0..labeled.len() {
            for j in (i + 1)..labeled.len() {
                assert!(
                    !labeled[i].1.intersects(&labeled[j].1),
                    "Overlap in {:?} between {} ({:?}) and {} ({:?})",
                    scene.orientation,
                    labeled[i].0,
                    labeled[i].1,
                    labeled[j].0,
                    labeled[j].1,
                );
            }
        }
    }

    #[test]
    fn zero_overlaps_when_head_is_below_newer_branches_with_many_dirty_files() {
        // Reproduce the exact scenario from multi-branch repos where HEAD is
        // several rows down (not index 0) while newer commits sit on lanes 0 & 1.
        let commits = vec![
            sample_commit(
                "b100000",
                "newer branch top",
                "",
                "refs/heads/other",
                "b000000",
            ),
            sample_commit("f200000", "lane 1 top", "", "refs/heads/feat", "f100000"),
            sample_commit("f100000", "lane 1 mid", "", "", "root000"),
            sample_commit(
                "h100000",
                "HEAD commit midway down",
                "Detailed body line",
                "HEAD -> refs/heads/main",
                "b000000",
            ),
            sample_commit("b000000", "shared ancestor", "", "", "root000"),
            sample_commit("root000", "root", "", "", ""),
        ];

        for file_count in [0usize, 1, 4, 10, 18] {
            let files: Vec<WorkingFileEntry> = (0..file_count)
                .map(|i| {
                    sample_file(
                        &format!("native/crates/mergeon-view-home/src/file_{i:02}.rs"),
                        "M",
                        15 + i as u64,
                        3,
                    )
                })
                .collect();
            let snapshot = ObserveSnapshot {
                current_branch: "main".into(),
                head_hash: Some("h100000".into()),
                commits: commits.clone(),
                working_tree: WorkingTreeSnapshot {
                    files,
                    total_additions: 200,
                    total_deletions: 40,
                    staged_count: 1,
                    unstaged_count: file_count.saturating_sub(1),
                },
                ..Default::default()
            };

            let vertical = CanvasScene::build(&snapshot, CanvasOrientation::Vertical);
            assert_zero_scene_overlaps(&vertical);

            let horizontal = CanvasScene::build(&snapshot, CanvasOrientation::Horizontal);
            assert_zero_scene_overlaps(&horizontal);
        }
    }

    #[test]
    fn manual_offsets_move_nodes_and_update_edges_and_wires() {
        let snapshot = ObserveSnapshot {
            current_branch: "main".into(),
            head_hash: Some("c2".into()),
            commits: vec![
                sample_commit("c2", "head commit", "", "HEAD -> refs/heads/main", "c1"),
                sample_commit("c1", "parent commit", "", "", ""),
            ],
            working_tree: WorkingTreeSnapshot {
                files: vec![sample_file("src/a.rs", "M", 10, 2)],
                total_additions: 10,
                total_deletions: 2,
                staged_count: 0,
                unstaged_count: 1,
            },
            ..Default::default()
        };

        let base = CanvasScene::build(&snapshot, CanvasOrientation::Vertical);
        let mut offsets = CanvasManualOffsets::default();
        assert!(offsets.is_empty());
        offsets.translate_commit("c2", 45.0, -30.0);
        offsets.translate_hub(80.0, 20.0);
        offsets.translate_satellite("src/a.rs", -400.0, 15.0);
        assert!(!offsets.is_empty());

        let moved =
            CanvasScene::build_with_offsets(&snapshot, CanvasOrientation::Vertical, &offsets);
        assert!((moved.commits[0].node_pos.0 - (base.commits[0].node_pos.0 + 45.0)).abs() < 0.01);
        assert!((moved.commits[0].node_pos.1 - (base.commits[0].node_pos.1 - 30.0)).abs() < 0.01);
        assert!((moved.edges[0].from.0 - moved.commits[0].node_pos.0).abs() < 0.01);
        assert!((moved.working_hub.wire_from_head.0.0 - moved.head_pos.0).abs() < 0.01);
        assert!((moved.working_hub.hub_rect.x - (base.working_hub.hub_rect.x + 80.0)).abs() < 0.01);
        // Satellite dragged to the left of the hub flips its connector to hub's left edge.
        let sat = &moved.working_hub.satellites[0];
        assert!((sat.hub_exit.0 - moved.working_hub.hub_rect.x).abs() < 0.01);
        assert!((sat.anchor.0 - sat.rect.right()).abs() < 0.01);
    }

    #[test]
    fn compact_dir_prefix_preserves_distinguishing_trailing_folders() {
        assert_eq!(compact_dir_prefix("src/", 28), "src/");
        let src = compact_dir_prefix("native/crates/mergeon-view-home/src/", 28);
        let tests = compact_dir_prefix("native/crates/mergeon-view-home/tests/", 28);
        assert!(src.ends_with("/src/"), "got {src}");
        assert!(tests.ends_with("/tests/"), "got {tests}");
        assert_ne!(src, tests);
        assert!(src.chars().count() <= 28);
        assert!(tests.chars().count() <= 28);
    }

    #[test]
    fn canvas_filter_supports_scopes_depth_remote_hiding_and_worktrees_without_overlaps() {
        let snapshot = ObserveSnapshot {
            current_branch: "feature/live".into(),
            head_hash: Some("feat2".into()),
            commits: vec![
                sample_commit(
                    "rem01",
                    "remote only stale",
                    "",
                    "refs/remotes/origin/stale-remote",
                    "root0",
                ),
                sample_commit(
                    "wt001",
                    "worktree branch tip",
                    "",
                    "refs/heads/feature/wt-agent",
                    "main1",
                ),
                sample_commit(
                    "feat2",
                    "HEAD feature commit 2",
                    "",
                    "HEAD -> refs/heads/feature/live",
                    "feat1",
                ),
                sample_commit("feat1", "HEAD feature commit 1", "", "", "main1"),
                sample_commit("main1", "main base tip", "", "refs/heads/main", "main0"),
                sample_commit(
                    "old01",
                    "stale branch from older main",
                    "",
                    "refs/heads/feature/old-experiment",
                    "main0",
                ),
                sample_commit("main0", "main older", "", "", "root0"),
                sample_commit("root0", "root", "", "", ""),
                sample_commit("orph1", "unrelated orphan", "", "refs/heads/gh-pages", ""),
            ],
            working_tree: WorkingTreeSnapshot {
                files: vec![
                    sample_file("src/a.rs", "M", 12, 3),
                    sample_file("src/b.rs", "A", 40, 0),
                ],
                total_additions: 52,
                total_deletions: 3,
                staged_count: 1,
                unstaged_count: 1,
            },
            worktrees: vec![
                ObservedWorktree {
                    name: "mergeon".into(),
                    path: "/repo/mergeon".into(),
                    branch: Some("feature/live".into()),
                    head_hash: Some("feat2".into()),
                    is_main: true,
                    is_current: true,
                    dirty_files: 2,
                    additions: 52,
                    deletions: 3,
                },
                ObservedWorktree {
                    name: "mergeon-agent-wt".into(),
                    path: "/repo/mergeon-agent-wt".into(),
                    branch: Some("feature/wt-agent".into()),
                    head_hash: Some("wt001".into()),
                    is_main: false,
                    is_current: false,
                    dirty_files: 3,
                    additions: 88,
                    deletions: 14,
                },
            ],
            ..Default::default()
        };

        // 1. Default filter hides remote-only branch `origin/stale-remote`.
        let default_filtered = filter_snapshot_commits(&snapshot, &CanvasFilter::default());
        assert!(!default_filtered.iter().any(|c| c.full_hash == "rem01"));
        assert!(default_filtered.iter().any(|c| c.full_hash == "feat2"));

        // 2. CurrentBranch shows only HEAD's direct lineage.
        let current_only = filter_snapshot_commits(
            &snapshot,
            &CanvasFilter {
                scope: CanvasScope::CurrentBranch,
                ..CanvasFilter::default()
            },
        );
        let current_hashes: HashSet<&str> =
            current_only.iter().map(|c| c.full_hash.as_str()).collect();
        assert!(current_hashes.contains("feat2"));
        assert!(current_hashes.contains("main1"));
        assert!(!current_hashes.contains("wt001"));
        assert!(!current_hashes.contains("orph1"));

        // 3. BranchAndDerived(main) keeps main + derived branches/worktrees, excludes orphan.
        let derived = filter_snapshot_commits(
            &snapshot,
            &CanvasFilter {
                scope: CanvasScope::BranchAndDerived {
                    base_branch: Some("main".into()),
                },
                ..CanvasFilter::default()
            },
        );
        let derived_hashes: HashSet<&str> = derived.iter().map(|c| c.full_hash.as_str()).collect();
        assert!(derived_hashes.contains("main1"));
        assert!(derived_hashes.contains("feat2"));
        assert!(derived_hashes.contains("wt001"));
        assert!(!derived_hashes.contains("old01"));
        assert!(!derived_hashes.contains("orph1"));
        assert!(!derived_hashes.contains("rem01"));

        // 4. ActiveWorktrees keeps HEAD + linked worktree lineages only.
        let wt_only = filter_snapshot_commits(
            &snapshot,
            &CanvasFilter {
                scope: CanvasScope::ActiveWorktrees,
                ..CanvasFilter::default()
            },
        );
        let wt_hashes: HashSet<&str> = wt_only.iter().map(|c| c.full_hash.as_str()).collect();
        assert!(wt_hashes.contains("feat2"));
        assert!(wt_hashes.contains("wt001"));
        assert!(!wt_hashes.contains("orph1"));

        // 5. SinceBase keeps ahead commits + compact base context.
        let since_base = filter_snapshot_commits(
            &snapshot,
            &CanvasFilter {
                scope: CanvasScope::CurrentBranch,
                depth: CanvasDepth::SinceBase,
                ..CanvasFilter::default()
            },
        );
        assert!(since_base.iter().any(|c| c.full_hash == "feat2"));
        assert!(since_base.iter().any(|c| c.full_hash == "feat1"));
        assert!(since_base.iter().any(|c| c.full_hash == "main1"));

        // 6. Collapse satellites hides satellite cards while keeping hub totals.
        let collapsed = CanvasScene::build_filtered(
            &snapshot,
            CanvasOrientation::Vertical,
            &CanvasFilter {
                collapse_satellites: true,
                ..CanvasFilter::default()
            },
            &CanvasManualOffsets::default(),
        );
        assert!(collapsed.working_hub.satellites.is_empty());
        assert_eq!(collapsed.working_hub.total_files, 2);

        // 7. Linked worktree mini-hubs render with ZERO overlap in both orientations!
        for orientation in [CanvasOrientation::Vertical, CanvasOrientation::Horizontal] {
            let scene = CanvasScene::build_filtered(
                &snapshot,
                orientation,
                &CanvasFilter::default(),
                &CanvasManualOffsets::default(),
            );
            assert_eq!(scene.worktree_badges.len(), 1);
            assert_eq!(scene.worktree_badges[0].name, "mergeon-agent-wt");
            assert_zero_scene_overlaps(&scene);
        }
    }

    #[test]
    fn corridor_routed_branch_and_merge_edges_never_pass_behind_commit_cards() {
        let snapshot = ObserveSnapshot {
            current_branch: "development".into(),
            head_hash: Some("m1".into()),
            commits: vec![
                sample_commit(
                    "m1",
                    "Merge branch 'feature/revision'",
                    "",
                    "HEAD -> refs/heads/development",
                    "d1 f2",
                ),
                sample_commit(
                    "f2",
                    "feature commit 2",
                    "",
                    "refs/heads/feature/revision",
                    "f1",
                ),
                sample_commit("d1", "dev commit 1", "", "", "base"),
                sample_commit("f1", "feature commit 1", "", "", "base"),
                sample_commit("base", "common base", "", "", ""),
            ],
            ..Default::default()
        };

        for show_commit_details in [false, true] {
            let expected_h = if show_commit_details {
                CARD_HEIGHT
            } else {
                COMPACT_CARD_HEIGHT
            };
            let filter = CanvasFilter {
                show_commit_details,
                ..CanvasFilter::unfiltered()
            };
            for orientation in [CanvasOrientation::Vertical, CanvasOrientation::Horizontal] {
                let scene = CanvasScene::build_filtered(
                    &snapshot,
                    orientation,
                    &filter,
                    &CanvasManualOffsets::default(),
                );
                assert!(!scene.edges.is_empty());
                assert_zero_scene_overlaps(&scene);
                for commit in &scene.commits {
                    assert!(
                        (commit.card_rect.height - expected_h).abs() < 0.01,
                        "expected card height {expected_h}, got {}",
                        commit.card_rect.height
                    );
                }
                for edge in &scene.edges {
                    let samples = edge.sample_points(24);
                    assert!(!samples.is_empty());
                    for (px, py) in samples {
                        for commit in &scene.commits {
                            assert!(
                                !commit.card_rect.contains_point(px, py),
                                "Edge {} -> {} (details={show_commit_details}) in {:?} passed behind card {} at ({px:.1}, {py:.1}) inside {:?}",
                                edge.from_hash,
                                edge.to_hash,
                                orientation,
                                commit.hash,
                                commit.card_rect
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn worktree_display_labels_promote_branch_for_autogenerated_folders() {
        assert_eq!(
            worktree_display_labels(
                "t3-1889672b-d079b1659f5b5fa8",
                Some("t3/repo-workspace-groups")
            ),
            (
                "t3/repo-workspace-groups".to_string(),
                "t3-1889672b-d079b1659f5b5fa8".to_string()
            )
        );
        assert_eq!(
            worktree_display_labels("demo-agent-wt", Some("feature/wt-agent")),
            ("demo-agent-wt".to_string(), "feature/wt-agent".to_string())
        );
    }
}
