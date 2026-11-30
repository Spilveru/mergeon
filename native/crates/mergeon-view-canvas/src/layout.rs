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
use mergeon_observe::{ObserveSnapshot, WorkingFileEntry};

/// Maximum number of dirty working-tree file cards fanned around the hub.
/// Additional files are summarized by an overflow pill that opens the full list.
pub const MAX_VISIBLE_SATELLITES: usize = 14;

/// Commit card dimensions in world units (Standard zoom = 1.0).
pub const CARD_WIDTH: f32 = 236.0;
pub const CARD_HEIGHT: f32 = 106.0;

/// Horizontal orientation spacing.
pub const H_STEP_X: f32 = 286.0;
pub const H_LANE_STEP_Y: f32 = 172.0;
pub const H_CARD_OFFSET_Y: f32 = 18.0;

/// Vertical orientation spacing.
pub const V_STEP_Y: f32 = 144.0;
pub const V_LANE_STEP_X: f32 = 300.0;
pub const V_CARD_OFFSET_X: f32 = 22.0;

/// Working Tree Hub dimensions.
pub const HUB_WIDTH: f32 = 232.0;
pub const HUB_HEIGHT: f32 = 94.0;

/// File satellite card dimensions.
pub const SATELLITE_WIDTH: f32 = 228.0;
pub const SATELLITE_HEIGHT: f32 = 54.0;
pub const SATELLITE_GAP_Y: f32 = 12.0;
pub const SATELLITE_COL_GAP_X: f32 = 20.0;
pub const OVERFLOW_HEIGHT: f32 = 34.0;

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

/// Smooth cubic Bézier edge connecting a child commit to one of its parents.
#[derive(Debug, Clone, PartialEq)]
pub struct BranchEdge {
    pub from: (f32, f32),
    pub to: (f32, f32),
    pub ctrl1: (f32, f32),
    pub ctrl2: (f32, f32),
    pub lane: usize,
    pub color_spec: String,
    pub from_hash: String,
    pub to_hash: String,
    pub is_merge: bool,
}

impl BranchEdge {
    /// Conservative axis-aligned bounding box enclosing the Bézier hull.
    pub fn bounds(&self) -> CanvasRect {
        CanvasRect::from_points(&[self.from, self.to, self.ctrl1, self.ctrl2]).expanded(8.0)
    }
}

/// A dirty working-tree file orbiting the Live Working Tree Hub.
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
    pub anchor: (f32, f32),
}

/// Layout of the Live Working Tree Hub and its orbiting dirty-file satellites.
#[derive(Debug, Clone, PartialEq)]
pub struct WorkingHubLayout {
    pub hub_pos: (f32, f32),
    pub hub_rect: CanvasRect,
    pub wire_from_head: ((f32, f32), (f32, f32)),
    pub satellites: Vec<FileSatelliteNode>,
    pub overflow_count: usize,
    pub overflow_rect: Option<CanvasRect>,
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

/// Complete laid-out scene for the Live Canvas.
#[derive(Debug, Clone, PartialEq)]
pub struct CanvasScene {
    pub orientation: CanvasOrientation,
    pub commits: Vec<CommitCardNode>,
    pub edges: Vec<BranchEdge>,
    pub working_hub: WorkingHubLayout,
    pub bounds: CanvasRect,
    pub head_pos: (f32, f32),
    pub head_hash: Option<String>,
    pub lane_count: usize,
}

impl Default for CanvasScene {
    fn default() -> Self {
        Self::build(&ObserveSnapshot::default(), CanvasOrientation::Horizontal)
    }
}

impl CanvasScene {
    /// Builds a deterministic, GPUI-free canvas scene from an `ObserveSnapshot`.
    pub fn build(snapshot: &ObserveSnapshot, orientation: CanvasOrientation) -> Self {
        let rows = normalize_and_graph_commits(&snapshot.commits, &snapshot.current_branch);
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

            let (node_pos, card_rect) = commit_geometry(index, lane, orientation);
            let parents: Vec<String> = row.parents.split_whitespace().map(str::to_string).collect();
            let is_merge = parents.len() > 1;
            let full_hash = if row.full_hash.is_empty() {
                row.hash.clone()
            } else {
                row.full_hash.clone()
            };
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

        // Build Bézier edges connecting every commit to each visible parent.
        let mut edges = Vec::new();
        for node in &commits {
            for (parent_idx, parent_hash) in node.parents.iter().enumerate() {
                let Some(&target_idx) = by_full_hash.get(parent_hash) else {
                    continue;
                };
                let parent = &commits[target_idx];
                let is_merge_edge = parent_idx > 0;
                let (ctrl1, ctrl2) =
                    edge_control_points(node.node_pos, parent.node_pos, orientation);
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
                    ctrl1,
                    ctrl2,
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

        let working_hub = layout_working_hub(head_pos, &snapshot.working_tree, orientation);
        let bounds = compute_scene_bounds(&commits, &working_hub);

        Self {
            orientation,
            commits,
            edges,
            working_hub,
            bounds,
            head_pos,
            head_hash,
            lane_count,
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
) -> ((f32, f32), CanvasRect) {
    match orientation {
        CanvasOrientation::Horizontal => {
            // Newest / HEAD on the right (x = 0), older commits extending left.
            let x = -(index as f32) * H_STEP_X;
            let y = lane as f32 * H_LANE_STEP_Y;
            let card_rect = CanvasRect::new(
                x - CARD_WIDTH * 0.5,
                y + H_CARD_OFFSET_Y,
                CARD_WIDTH,
                CARD_HEIGHT,
            );
            ((x, y), card_rect)
        }
        CanvasOrientation::Vertical => {
            // Newest / HEAD at the top (y = 0), older commits going downward.
            let x = lane as f32 * V_LANE_STEP_X;
            let y = index as f32 * V_STEP_Y;
            let card_rect = CanvasRect::new(
                x + V_CARD_OFFSET_X,
                y - CARD_HEIGHT * 0.5,
                CARD_WIDTH,
                CARD_HEIGHT,
            );
            ((x, y), card_rect)
        }
    }
}

fn edge_control_points(
    from: (f32, f32),
    to: (f32, f32),
    orientation: CanvasOrientation,
) -> ((f32, f32), (f32, f32)) {
    match orientation {
        CanvasOrientation::Horizontal => {
            let dx = (from.0 - to.0).abs().max(48.0);
            let handle = (dx * 0.45).min(180.0);
            ((from.0 - handle, from.1), (to.0 + handle, to.1))
        }
        CanvasOrientation::Vertical => {
            let dy = (to.1 - from.1).abs().max(48.0);
            let handle = (dy * 0.45).min(160.0);
            ((from.0, from.1 + handle), (to.0, to.1 - handle))
        }
    }
}

fn layout_working_hub(
    head_pos: (f32, f32),
    working_tree: &mergeon_observe::WorkingTreeSnapshot,
    orientation: CanvasOrientation,
) -> WorkingHubLayout {
    let (hub_pos, hub_rect, wire_from_head, sat_origin_x, sat_center_y) = match orientation {
        CanvasOrientation::Horizontal => {
            let hub_x = head_pos.0 + 216.0;
            let hub_y = head_pos.1;
            let rect = CanvasRect::new(hub_x, hub_y - HUB_HEIGHT * 0.5, HUB_WIDTH, HUB_HEIGHT);
            (
                (hub_x, hub_y),
                rect,
                (head_pos, (rect.x, hub_y)),
                rect.right() + 58.0,
                hub_y,
            )
        }
        CanvasOrientation::Vertical => {
            let hub_x = head_pos.0 - 18.0;
            let hub_bottom = head_pos.1 - 76.0;
            let rect = CanvasRect::new(hub_x, hub_bottom - HUB_HEIGHT, HUB_WIDTH, HUB_HEIGHT);
            let hub_center_y = rect.center().1;
            (
                (head_pos.0, hub_bottom),
                rect,
                (head_pos, (head_pos.0, rect.bottom())),
                rect.right() + 56.0,
                hub_center_y,
            )
        }
    };

    let visible_count = working_tree.files.len().min(MAX_VISIBLE_SATELLITES);
    let overflow_count = working_tree
        .files
        .len()
        .saturating_sub(MAX_VISIBLE_SATELLITES);

    let cols = if visible_count > 7 { 2 } else { 1 };
    let rows_per_col = if cols == 2 {
        visible_count.div_ceil(2)
    } else {
        visible_count
    };

    let mut satellites = Vec::with_capacity(visible_count);
    let step_y = SATELLITE_HEIGHT + SATELLITE_GAP_Y;
    let total_col_height = if rows_per_col == 0 {
        0.0
    } else {
        rows_per_col as f32 * SATELLITE_HEIGHT
            + (rows_per_col.saturating_sub(1)) as f32 * SATELLITE_GAP_Y
    };
    let start_y = sat_center_y - total_col_height * 0.5;

    for (idx, file) in working_tree.files.iter().take(visible_count).enumerate() {
        let (col, row) = if cols == 2 {
            (idx / rows_per_col, idx % rows_per_col)
        } else {
            (0, idx)
        };
        let x = sat_origin_x + col as f32 * (SATELLITE_WIDTH + SATELLITE_COL_GAP_X);
        let y = start_y + row as f32 * step_y;
        let rect = CanvasRect::new(x, y, SATELLITE_WIDTH, SATELLITE_HEIGHT);
        let anchor = (rect.x, rect.center().1);
        satellites.push(build_satellite_node(file, rect, anchor));
    }

    let overflow_rect = if overflow_count > 0 {
        let y = start_y + rows_per_col as f32 * step_y + 4.0;
        Some(CanvasRect::new(
            sat_origin_x,
            y,
            SATELLITE_WIDTH,
            OVERFLOW_HEIGHT,
        ))
    } else {
        None
    };

    WorkingHubLayout {
        hub_pos,
        hub_rect,
        wire_from_head,
        satellites,
        overflow_count,
        overflow_rect,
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
    }
}

pub fn split_path(path: &str) -> (String, String) {
    match path.rfind('/') {
        Some(idx) => (path[..=idx].to_string(), path[idx + 1..].to_string()),
        None => (String::new(), path.to_string()),
    }
}

fn compute_scene_bounds(commits: &[CommitCardNode], hub: &WorkingHubLayout) -> CanvasRect {
    let mut bounds = hub.hub_rect;
    for sat in &hub.satellites {
        bounds = bounds.union(&sat.rect);
    }
    if let Some(overflow) = &hub.overflow_rect {
        bounds = bounds.union(overflow);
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
            timestamp_ms: 1000,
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
    fn satellites_cap_at_fourteen_with_overflow_count() {
        let files: Vec<WorkingFileEntry> = (0..20)
            .map(|i| sample_file(&format!("src/file_{i:02}.rs"), "M", 10 + i as u64, 2))
            .collect();
        let snapshot = ObserveSnapshot {
            working_tree: WorkingTreeSnapshot {
                files,
                total_additions: 390,
                total_deletions: 40,
                staged_count: 0,
                unstaged_count: 20,
            },
            ..Default::default()
        };

        let scene = CanvasScene::build(&snapshot, CanvasOrientation::Horizontal);
        assert_eq!(scene.working_hub.satellites.len(), MAX_VISIBLE_SATELLITES);
        assert_eq!(scene.working_hub.overflow_count, 6);
        assert!(scene.working_hub.overflow_rect.is_some());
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
}
