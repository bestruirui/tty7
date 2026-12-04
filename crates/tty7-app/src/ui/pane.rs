use std::cell::Cell;
use std::rc::Rc;

use gpui::component::ActiveTheme as _;
use gpui::{App, Bounds, MouseButton, MouseMoveEvent, MouseUpEvent, Pixels, Window, canvas, div};
use gpui::{Axis, Entity, InteractiveElement as _, prelude::*, px};

use crate::terminal::view::TerminalView;
use crate::ui::pending_pane::PendingPane;

const MIN_RATIO: f32 = 0.1;
const MAX_RATIO: f32 = 0.9;
const DIVIDER_THICKNESS: f32 = 5.;

/// How opaque a dragged (lifted) pane's terminal paints, blended toward the
/// window background. The terminal reads it through `TerminalView::dim`; kept
/// here so that field's docs can point at the real numbers instead of
/// duplicating them.
pub(crate) const LIFTED_DIM: f32 = 0.45;
/// How opaque an unfocused pane in a split paints while `dim_inactive_panes`
/// is on.
pub(crate) const INACTIVE_DIM: f32 = 0.55;

#[derive(Clone)]
pub enum PaneSlot {
    Ready(Entity<TerminalView>),
    Connecting(Entity<PendingPane>),
}

/// Two slots are the same pane when they hold the same view. The payload is a
/// handle, so identity is all there is to compare — and it is what the layout
/// operations below need in order to tell "this changed nothing" from a move.
impl PartialEq for PaneSlot {
    fn eq(&self, other: &Self) -> bool {
        self.entity_id() == other.entity_id()
    }
}

impl PaneSlot {
    pub fn pane_id(&self, cx: &App) -> Option<uuid::Uuid> {
        match self {
            PaneSlot::Ready(view) => Some(view.read(cx).pane_id),
            PaneSlot::Connecting(pending) => Some(pending.read(cx).pane_id()),
        }
    }

    pub fn entity_id(&self) -> gpui::EntityId {
        match self {
            PaneSlot::Ready(v) => v.entity_id(),
            PaneSlot::Connecting(v) => v.entity_id(),
        }
    }

    pub fn terminal(&self) -> Option<&Entity<TerminalView>> {
        match self {
            PaneSlot::Ready(v) => Some(v),
            PaneSlot::Connecting(_) => None,
        }
    }

    pub fn contains_focused(&self, window: &Window, cx: &App) -> bool {
        match self {
            PaneSlot::Ready(v) => v.read(cx).focus_handle.contains_focused(window, cx),
            PaneSlot::Connecting(v) => v.read(cx).focus_handle.contains_focused(window, cx),
        }
    }

    pub fn focus_handle(&self, cx: &App) -> gpui::FocusHandle {
        match self {
            PaneSlot::Ready(v) => v.read(cx).focus_handle.clone(),
            PaneSlot::Connecting(v) => v.read(cx).focus_handle.clone(),
        }
    }
}

/// Drag previews use independent split sizes; see [`Pane::deep_clone`].
pub enum Pane<L = PaneSlot> {
    Leaf(L),
    Split {
        axis: Axis,
        a: Box<Pane<L>>,
        b: Box<Pane<L>>,
        ratio: Rc<Cell<f32>>,
        dragging: Rc<Cell<bool>>,
    },
    Empty,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Dir {
    Left,
    Right,
    Up,
    Down,
}

impl Dir {
    pub fn axis(self) -> Axis {
        match self {
            Dir::Left | Dir::Right => Axis::Horizontal,
            Dir::Up | Dir::Down => Axis::Vertical,
        }
    }

    /// Whether a pane placed on this side lands in the `a` child of the split
    /// that holds it — the side the layout draws first.
    pub fn leads(self) -> bool {
        matches!(self, Dir::Left | Dir::Up)
    }

    fn grows(self) -> bool {
        matches!(self, Dir::Right | Dir::Down)
    }

    /// The direction that undoes a move this way.
    pub fn opposite(self) -> Dir {
        match self {
            Dir::Left => Dir::Right,
            Dir::Right => Dir::Left,
            Dir::Up => Dir::Down,
            Dir::Down => Dir::Up,
        }
    }
}

/// What a tab wants drawn around its panes this frame.
pub(crate) struct PaneChrome {
    /// Fade every pane but the focused one.
    pub dim_inactive: bool,
    /// Whether a pane can be picked up and put somewhere else. False for a tab
    /// holding one pane: there is nowhere to move it to.
    pub rearrangeable: bool,
    /// The pane whose top edge the pointer is near. The leaves write it as the
    /// pointer crosses their reveal bands and the same frame's siblings read
    /// it, so at most one grip is ever drawn.
    pub hovered: Rc<Cell<Option<gpui::EntityId>>>,
    /// The pane being dragged, drawn faded where it came from.
    pub lifted: Option<gpui::EntityId>,
    pub drag: crate::ui::pane_drag::PaneDragState,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

fn overlap_1d(a0: f32, alen: f32, b0: f32, blen: f32) -> f32 {
    ((a0 + alen).min(b0 + blen) - a0.max(b0)).max(0.0)
}

/// Slack for the arithmetic behind `leaf_rects`: ratios multiply out down the
/// tree, so edges that meet exactly in the layout can differ in the last bits.
const ADJACENCY_EPS: f32 = 1e-4;

/// How far `c` lies from `f` in `dir` and how much edge the two share, or
/// `None` when `c` is not on that side of `f` or only touches it at a corner.
fn adjacency(f: Rect, c: Rect, dir: Dir) -> Option<(f32, f32)> {
    let (dist, overlap) = match dir {
        Dir::Left => (f.x - (c.x + c.w), overlap_1d(f.y, f.h, c.y, c.h)),
        Dir::Right => (c.x - (f.x + f.w), overlap_1d(f.y, f.h, c.y, c.h)),
        Dir::Up => (f.y - (c.y + c.h), overlap_1d(f.x, f.w, c.x, c.w)),
        Dir::Down => (c.y - (f.y + f.h), overlap_1d(f.x, f.w, c.x, c.w)),
    };
    (dist >= -ADJACENCY_EPS && overlap > ADJACENCY_EPS).then_some((dist, overlap))
}

pub enum CloseOutcome {
    NotFound,
    Collapsed,
    RemoveSelf,
}

impl<L: Clone> Pane<L> {
    pub fn split_node(axis: Axis, ratio: f32, a: Pane<L>, b: Pane<L>) -> Self {
        Pane::Split {
            axis,
            a: Box::new(a),
            b: Box::new(b),
            ratio: Rc::new(Cell::new(ratio.clamp(MIN_RATIO, MAX_RATIO))),
            dragging: Rc::new(Cell::new(false)),
        }
    }

    pub fn collect_leaves<'a>(&'a self, out: &mut Vec<L>) {
        match self {
            Pane::Leaf(v) => out.push(v.clone()),
            Pane::Split { a, b, .. } => {
                a.collect_leaves(out);
                b.collect_leaves(out);
            }
            Pane::Empty => {}
        }
    }

    pub fn leaves(&self) -> Vec<L> {
        let mut v = Vec::new();
        self.collect_leaves(&mut v);
        v
    }

    pub fn first_leaf(&self) -> Option<L> {
        match self {
            Pane::Leaf(v) => Some(v.clone()),
            Pane::Split { a, b, .. } => a.first_leaf().or_else(|| b.first_leaf()),
            Pane::Empty => None,
        }
    }

    /// Whether zooming the leaf `pred` names would actually hide anything.
    ///
    /// The zoom that gets marked in the chrome is the one a reader cannot see
    /// for themselves: a zoom naming a pane that has since exited names no
    /// leaf here, and a zoom over the last pane standing covers nothing. Both
    /// look exactly like an unzoomed single pane, so neither earns a badge.
    pub fn zoom_hides_siblings(&self, pred: impl Fn(&L) -> bool) -> bool {
        let leaves = self.leaves();
        leaves.len() > 1 && leaves.iter().any(pred)
    }

    pub fn leaf_matching_or_first(&self, pred: impl Fn(&L) -> bool) -> Option<L> {
        self.leaves()
            .into_iter()
            .find(|l| pred(l))
            .or_else(|| self.first_leaf())
    }

    fn replace_leaf_where(&mut self, is_target: &impl Fn(&L) -> bool, new: L) -> bool {
        match self {
            Pane::Leaf(v) => {
                if is_target(v) {
                    *v = new;
                    true
                } else {
                    false
                }
            }
            Pane::Split { a, b, .. } => {
                a.replace_leaf_where(is_target, new.clone()) || b.replace_leaf_where(is_target, new)
            }
            Pane::Empty => false,
        }
    }

    fn close_leaf_where(&mut self, is_target: &impl Fn(&L) -> bool) -> CloseOutcome {
        match self {
            Pane::Leaf(v) => {
                if is_target(v) {
                    CloseOutcome::RemoveSelf
                } else {
                    CloseOutcome::NotFound
                }
            }
            Pane::Split { .. } => {
                let a_outcome = if let Pane::Split { a, .. } = self {
                    a.close_leaf_where(is_target)
                } else {
                    unreachable!()
                };
                match a_outcome {
                    CloseOutcome::RemoveSelf => {
                        if let Pane::Split { b, .. } = std::mem::replace(self, Pane::Empty) {
                            *self = *b;
                        }
                        return CloseOutcome::Collapsed;
                    }
                    CloseOutcome::Collapsed => return CloseOutcome::Collapsed,
                    CloseOutcome::NotFound => {}
                }

                let b_outcome = if let Pane::Split { b, .. } = self {
                    b.close_leaf_where(is_target)
                } else {
                    unreachable!()
                };
                match b_outcome {
                    CloseOutcome::RemoveSelf => {
                        if let Pane::Split { a, .. } = std::mem::replace(self, Pane::Empty) {
                            *self = *a;
                        }
                        CloseOutcome::Collapsed
                    }
                    other => other,
                }
            }
            Pane::Empty => CloseOutcome::NotFound,
        }
    }

    /// Lifts a leaf out of the tree, collapsing the split that held it.
    ///
    /// Answers `None` for the last pane in the tab: there is nowhere to put it
    /// back that is not where it already is, and a tree with no leaves is not a
    /// state this type is allowed to be in.
    fn take_leaf_where(&mut self, is_target: &impl Fn(&L) -> bool) -> Option<L> {
        let taken = self.leaves().into_iter().find(|l| is_target(l))?;
        match self.close_leaf_where(is_target) {
            CloseOutcome::Collapsed => Some(taken),
            CloseOutcome::RemoveSelf | CloseOutcome::NotFound => None,
        }
    }

    /// A copy with sizes of its own, safe to try a rearrangement out on.
    ///
    /// Resizing a drag preview must not change the tree still on screen.
    pub fn deep_clone(&self) -> Self {
        match self {
            Pane::Leaf(v) => Pane::Leaf(v.clone()),
            Pane::Empty => Pane::Empty,
            Pane::Split {
                axis, ratio, a, b, ..
            } => Pane::split_node(*axis, ratio.get(), a.deep_clone(), b.deep_clone()),
        }
    }

    /// Lifts a leaf out of this tree, for whoever is taking it somewhere this
    /// tree cannot reach — a tab of its own, say.
    ///
    /// `None` when the tree holds nothing else: the last pane in a tab has
    /// nowhere to go that is not where it already is.
    pub fn take_leaf(&mut self, target: &L) -> Option<L>
    where
        L: PartialEq,
    {
        self.take_leaf_where(&|v| v == target)
    }

    /// Trades two panes' places, each keeping the other's size.
    pub fn swap_leaves(&mut self, a: &L, b: &L) -> bool
    where
        L: PartialEq,
    {
        a != b && self.swap_leaves_where(&|v| v == a, &|v| v == b)
    }

    fn swap_leaves_where(
        &mut self,
        is_a: &impl Fn(&L) -> bool,
        is_b: &impl Fn(&L) -> bool,
    ) -> bool {
        let leaves = self.leaves();
        let Some(i) = leaves.iter().position(is_a) else {
            return false;
        };
        let Some(j) = leaves.iter().position(is_b) else {
            return false;
        };
        self.swap_leaf_indices(i, j)
    }

    fn collect_leaves_mut<'a>(&'a mut self, out: &mut Vec<&'a mut L>) {
        match self {
            Pane::Leaf(v) => out.push(v),
            Pane::Split { a, b, .. } => {
                a.collect_leaves_mut(out);
                b.collect_leaves_mut(out);
            }
            Pane::Empty => {}
        }
    }

    pub fn swap_leaf_indices(&mut self, i: usize, j: usize) -> bool {
        if i == j {
            return false;
        }
        let mut refs: Vec<&mut L> = Vec::new();
        self.collect_leaves_mut(&mut refs);
        let (lo, hi) = (i.min(j), i.max(j));
        if hi >= refs.len() {
            return false;
        }
        let (left, right) = refs.split_at_mut(hi);
        std::mem::swap(&mut *left[lo], &mut *right[0]);
        true
    }

    pub fn leaf_rects(&self) -> Vec<(L, Rect)> {
        let mut out = Vec::new();
        self.collect_rects(
            Rect {
                x: 0.0,
                y: 0.0,
                w: 1.0,
                h: 1.0,
            },
            &mut out,
        );
        out
    }

    fn collect_rects(&self, area: Rect, out: &mut Vec<(L, Rect)>) {
        match self {
            Pane::Leaf(v) => out.push((v.clone(), area)),
            Pane::Split {
                axis, a, b, ratio, ..
            } => {
                let r = ratio.get().clamp(MIN_RATIO, MAX_RATIO);
                match axis {
                    Axis::Horizontal => {
                        let aw = area.w * r;
                        a.collect_rects(Rect { w: aw, ..area }, out);
                        b.collect_rects(
                            Rect {
                                x: area.x + aw,
                                w: area.w - aw,
                                ..area
                            },
                            out,
                        );
                    }
                    Axis::Vertical => {
                        let ah = area.h * r;
                        a.collect_rects(Rect { h: ah, ..area }, out);
                        b.collect_rects(
                            Rect {
                                y: area.y + ah,
                                h: area.h - ah,
                                ..area
                            },
                            out,
                        );
                    }
                }
            }
            Pane::Empty => {}
        }
    }

    pub fn neighbor_in_direction(&self, from: usize, dir: Dir) -> Option<usize> {
        let rects = self.leaf_rects();
        Self::ranked_neighbor(&rects, from, dir).map(|(i, _)| i)
    }

    /// The pane a move in `dir` lands on and how far off it sits: nearest wins,
    /// and the widest shared edge breaks a tie.
    fn ranked_neighbor(rects: &[(L, Rect)], from: usize, dir: Dir) -> Option<(usize, f32)> {
        let f = rects.get(from)?.1;
        const EPS: f32 = ADJACENCY_EPS;
        let mut best: Option<(usize, f32, f32)> = None;
        for (i, (_, c)) in rects.iter().enumerate() {
            if i == from {
                continue;
            }
            let Some((dist, overlap)) = adjacency(f, *c, dir) else {
                continue;
            };
            let better = match best {
                None => true,
                Some((_, bd, bo)) => dist < bd - EPS || (dist <= bd + EPS && overlap > bo + EPS),
            };
            if better {
                best = Some((i, dist, overlap));
            }
        }
        best.map(|(i, dist, _)| (i, dist))
    }

    /// Whether a move in `dir` could land on `to` without stepping over
    /// anything: `to` shares an edge with that side of `from`, and nothing in
    /// that direction sits nearer.
    ///
    /// Lying on the right side is not enough on its own. In a row of three
    /// columns the far one also sits to the right of the first with a full edge
    /// in common, and treating that as adjacent would skip the column between
    /// them.
    pub fn is_adjacent_in_direction(&self, from: usize, to: usize, dir: Dir) -> bool {
        if from == to {
            return false;
        }
        let rects = self.leaf_rects();
        let (Some((_, f)), Some((_, c))) = (rects.get(from), rects.get(to)) else {
            return false;
        };
        let Some((dist, _)) = adjacency(*f, *c, dir) else {
            return false;
        };
        Self::ranked_neighbor(&rects, from, dir)
            .is_some_and(|(_, nearest)| dist <= nearest + ADJACENCY_EPS)
    }

    /// The pane a move in `dir` lands on, preferring `back` — where the last
    /// move the other way started — as long as it is still adjacent.
    ///
    /// Among the panes actually next to `from`, geometry can only rank by
    /// shared edge, so at a T-junction (one tall pane facing a stack) the
    /// reverse move lands on the same member of the stack whichever one you
    /// left, and going back and forth drifts (#738). Preferring where you came
    /// from settles that tie the only way the user can mean it.
    ///
    /// It settles a tie and nothing more: `back` still has to be one of the
    /// nearest panes that way, so a move can never step over the pane in
    /// between, however out of date the caller's memory is.
    pub fn focus_target_in_direction(
        &self,
        from: usize,
        dir: Dir,
        back: Option<usize>,
    ) -> Option<usize> {
        back.filter(|&back| self.is_adjacent_in_direction(from, back, dir))
            .or_else(|| self.neighbor_in_direction(from, dir))
    }

    pub fn resize_focused(&self, is_focused: &impl Fn(&L) -> bool, dir: Dir, step: f32) -> bool {
        let mut path: Vec<(&Pane<L>, bool)> = Vec::new();
        if !self.focus_path(is_focused, &mut path) {
            return false;
        }
        let target_axis = dir.axis();
        for (node, went_a) in path.iter().rev() {
            if let Pane::Split { axis, ratio, .. } = node {
                if *axis == target_axis {
                    let delta = if *went_a == dir.grows() { step } else { -step };
                    let r = (ratio.get() + delta).clamp(MIN_RATIO, MAX_RATIO);
                    ratio.set(r);
                    return true;
                }
            }
        }
        false
    }

    fn focus_path<'a>(
        &'a self,
        is_focused: &impl Fn(&L) -> bool,
        path: &mut Vec<(&'a Pane<L>, bool)>,
    ) -> bool {
        match self {
            Pane::Leaf(v) => is_focused(v),
            Pane::Split { a, b, .. } => {
                path.push((self, true));
                if a.focus_path(is_focused, path) {
                    return true;
                }
                path.pop();
                path.push((self, false));
                if b.focus_path(is_focused, path) {
                    return true;
                }
                path.pop();
                false
            }
            Pane::Empty => false,
        }
    }
}

impl Pane<PaneSlot> {
    pub fn focused_leaf(&self, window: &Window, cx: &App) -> Option<PaneSlot> {
        match self {
            Pane::Leaf(v) => v.contains_focused(window, cx).then(|| v.clone()),
            Pane::Split { a, b, .. } => a
                .focused_leaf(window, cx)
                .or_else(|| b.focused_leaf(window, cx)),
            Pane::Empty => None,
        }
    }

    pub fn focused_or_first_slot(&self, window: &Window, cx: &App) -> Option<PaneSlot> {
        self.focused_leaf(window, cx).or_else(|| self.first_leaf())
    }

    pub fn focused_or_first(&self, window: &Window, cx: &App) -> Option<Entity<TerminalView>> {
        self.focused_or_first_slot(window, cx)
            .and_then(|slot| slot.terminal().cloned())
    }

    pub fn terminals(&self) -> Vec<Entity<TerminalView>> {
        self.leaves()
            .iter()
            .filter_map(|slot| slot.terminal().cloned())
            .collect()
    }

    /// The pane focus moves to, `back` naming the pane the last move the other
    /// way started from. A `back` that is no longer a leaf here — closed, or
    /// left behind in another tab — is simply not found; one that is still here
    /// but no longer next to `from` loses to the pane that is.
    pub fn neighbor_in_dir(
        &self,
        dir: Dir,
        back: Option<gpui::EntityId>,
        window: &Window,
        cx: &App,
    ) -> Option<PaneSlot> {
        let focused = self.focused_leaf(window, cx)?;
        let leaves = self.leaves();
        let from = leaves
            .iter()
            .position(|l| l.entity_id() == focused.entity_id())?;
        let back = back.and_then(|id| leaves.iter().position(|l| l.entity_id() == id));
        let target = self.focus_target_in_direction(from, dir, back)?;
        leaves.get(target).cloned()
    }

    pub fn resize_focused_pane(&self, dir: Dir, step: f32, window: &Window, cx: &App) -> bool {
        let Some(focused) = self.focused_leaf(window, cx) else {
            return false;
        };
        self.resize_focused(&|v| v.entity_id() == focused.entity_id(), dir, step)
    }

    pub fn focused_index(&self, window: &Window, cx: &App) -> Option<usize> {
        let focused = self.focused_leaf(window, cx)?;
        self.leaves()
            .iter()
            .position(|l| l.entity_id() == focused.entity_id())
    }

    pub fn replace_leaf(&mut self, target: gpui::EntityId, new: PaneSlot) -> bool {
        self.replace_leaf_where(&|v| v.entity_id() == target, new)
    }

    pub(crate) fn render(
        &self,
        chrome: &PaneChrome,
        window: &mut Window,
        cx: &mut App,
    ) -> gpui::AnyElement {
        match self {
            Pane::Empty => div().into_any_element(),
            Pane::Leaf(v) => {
                let id = v.entity_id();
                let focused = v.contains_focused(window, cx);
                let lifted = chrome.lifted == Some(id);
                let grip = chrome.rearrangeable && chrome.lifted.is_none();
                // The terminal renders itself at this opacity by blending its
                // colours toward the window background (`TerminalView::dim`,
                // whose field docs explain why that beats an element-opacity
                // style). The connecting screen has no stacked content, so it
                // keeps the plain opacity style.
                let dim = if lifted {
                    LIFTED_DIM
                } else if chrome.dim_inactive && !focused {
                    INACTIVE_DIM
                } else {
                    1.0
                };
                div()
                    .size_full()
                    .relative()
                    .overflow_hidden()
                    .when(chrome.rearrangeable, |d| {
                        d.pt(px(crate::ui::pane_drag::HANDLE_STRIP))
                    })
                    .map(|d| match v {
                        PaneSlot::Ready(t) => {
                            t.update(cx, |v, _cx| v.set_dim(dim));
                            d.child(t.clone())
                        }
                        PaneSlot::Connecting(p) => {
                            d.when(dim < 1., |d| d.opacity(dim)).child(p.clone())
                        }
                    })
                    .when(grip, |d| {
                        d.child(crate::ui::pane_drag::reveal_band(id, &chrome.hovered))
                            .child(crate::ui::pane_drag::handle(
                                id,
                                chrome.hovered.get() == Some(id),
                                &chrome.drag,
                                cx,
                            ))
                    })
                    .into_any_element()
            }
            Pane::Split {
                axis,
                a,
                b,
                ratio,
                dragging,
            } => {
                let row = *axis == Axis::Horizontal;
                let r = ratio.get().clamp(MIN_RATIO, MAX_RATIO);

                // At rest the split is a v4 hairline in the divider tone — the
                // line between two panes that already carry their own content,
                // not the stronger rule that outlines a floating surface. Hover
                // and drag keep the accent the sidebar and right-panel edges
                // light up with, so every resize handle answers the same way.
                let idle = cx.theme().sidebar_border;
                let active = cx.theme().drag_border;
                let hairline = crate::ui::theme::hairline(window);

                let container: Rc<Cell<Option<Bounds<Pixels>>>> = Rc::new(Cell::new(None));

                let backing = canvas(
                    {
                        let container = container.clone();
                        move |bounds, _window, _cx| container.set(Some(bounds))
                    },
                    {
                        let container = container.clone();
                        let ratio = ratio.clone();
                        let dragging = dragging.clone();
                        move |_bounds, _state, window, _cx| {
                            window.on_mouse_event({
                                let container = container.clone();
                                let ratio = ratio.clone();
                                let dragging = dragging.clone();
                                move |ev: &MouseMoveEvent, _phase, window, _cx| {
                                    if !dragging.get() {
                                        return;
                                    }
                                    let Some(b) = container.get() else {
                                        return;
                                    };
                                    let span = if row { b.size.width } else { b.size.height };
                                    if span.as_f32() <= 0.0 {
                                        return;
                                    }
                                    let offset = if row {
                                        ev.position.x - b.origin.x
                                    } else {
                                        ev.position.y - b.origin.y
                                    };
                                    let new_ratio = offset / span;
                                    ratio.set(new_ratio.clamp(MIN_RATIO, MAX_RATIO));
                                    window.refresh();
                                }
                            });
                            window.on_mouse_event({
                                let dragging = dragging.clone();
                                move |_ev: &MouseUpEvent, _phase, window, cx| {
                                    if dragging.get() {
                                        dragging.set(false);
                                        if let Some(app) =
                                            crate::ui::windows::WindowRegistry::app_in(cx, window)
                                        {
                                            app.update(cx, |app, cx| app.save_split_ratios(cx));
                                        }
                                        window.refresh();
                                    }
                                }
                            });
                        }
                    },
                )
                .absolute()
                .size_full();

                let line_color = if dragging.get() { active } else { idle };
                // A lit handle goes back to a whole pixel: a hairline of accent
                // is too faint to say "this is what you are holding".
                let line = if dragging.get() { px(1.) } else { hairline };
                // The gutter stays 5px so the split looks the same; the target
                // is the 8px the sidebar and right-panel edges already hand
                // you. The extra 1.5px a side reaches into the pane's own 8px
                // GRID_PAD_X, so it never covers a cell of terminal text.
                let overhang =
                    (crate::ui::right_panel::RESIZE_HANDLE_WIDTH - DIVIDER_THICKNESS).max(0.) / 2.;
                let grab = div()
                    .occlude()
                    .absolute()
                    .when(row, |d| {
                        d.top_0()
                            .h_full()
                            .left(px(-overhang))
                            .w(px(DIVIDER_THICKNESS + overhang * 2.))
                            .cursor_col_resize()
                    })
                    .when(!row, |d| {
                        d.left_0()
                            .w_full()
                            .top(px(-overhang))
                            .h(px(DIVIDER_THICKNESS + overhang * 2.))
                            .cursor_row_resize()
                    })
                    .on_mouse_down(MouseButton::Left, {
                        let dragging = dragging.clone();
                        move |_ev, window, _cx| {
                            dragging.set(true);
                            window.refresh();
                        }
                    });
                let divider = div()
                    .group("split-divider")
                    .flex_none()
                    .relative()
                    .flex()
                    .items_center()
                    .justify_center()
                    .when(row, |d| d.w(px(DIVIDER_THICKNESS)).h_full())
                    .when(!row, |d| d.h(px(DIVIDER_THICKNESS)).w_full())
                    .child(
                        div()
                            .when(row, |d| d.w(line).h_full())
                            .when(!row, |d| d.h(line).w_full())
                            .bg(line_color)
                            .group_hover("split-divider", move |s| match row {
                                true => s.bg(active).w(px(1.)),
                                false => s.bg(active).h(px(1.)),
                            }),
                    )
                    .child(grab);

                div()
                    .size_full()
                    .relative()
                    .flex()
                    .when(row, |d| d.flex_row())
                    .when(!row, |d| d.flex_col())
                    .child(backing)
                    .child(
                        div()
                            .flex_grow(r)
                            .flex_shrink(1.)
                            .flex_basis(px(0.))
                            .min_w_0()
                            .min_h_0()
                            .child(a.render(chrome, window, cx)),
                    )
                    .child(divider)
                    .child(
                        div()
                            .flex_grow(1. - r)
                            .flex_shrink(1.)
                            .flex_basis(px(0.))
                            .min_w_0()
                            .min_h_0()
                            .child(b.render(chrome, window, cx)),
                    )
                    .into_any_element()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestPane = Pane<u32>;

    fn is(id: u32) -> impl Fn(&u32) -> bool {
        move |v| *v == id
    }

    fn assert_well_formed(pane: &TestPane) {
        match pane {
            Pane::Leaf(_) => {}
            Pane::Split { a, b, ratio, .. } => {
                let r = ratio.get();
                assert!(
                    (MIN_RATIO..=MAX_RATIO).contains(&r),
                    "split ratio {r} escaped the legal band"
                );
                assert!(!matches!(**a, Pane::Empty), "split kept an Empty `a` child");
                assert!(!matches!(**b, Pane::Empty), "split kept an Empty `b` child");
                assert_well_formed(a);
                assert_well_formed(b);
            }
            Pane::Empty => panic!("Empty node left in a live tree"),
        }
    }

    fn split(pane: &mut TestPane, target: u32, axis: Axis, new: u32) {
        match pane {
            Pane::Leaf(id) if *id == target => {
                *pane = Pane::split_node(axis, 0.5, Pane::Leaf(target), Pane::Leaf(new));
            }
            Pane::Split { a, b, .. } => {
                if a.leaves().contains(&target) {
                    split(a, target, axis, new);
                } else {
                    split(b, target, axis, new);
                }
            }
            _ => panic!("split target {target} not found"),
        }
    }

    #[test]
    fn split_node_clamps_restored_ratio_into_legal_band() {
        for (given, expected) in [
            (0.0, MIN_RATIO),
            (-1.0, MIN_RATIO),
            (1.0, MAX_RATIO),
            (7.5, MAX_RATIO),
            (0.3, 0.3),
        ] {
            let node = TestPane::split_node(Axis::Vertical, given, Pane::Leaf(1), Pane::Leaf(2));
            match &node {
                Pane::Split { ratio, .. } => assert_eq!(ratio.get(), expected),
                _ => unreachable!(),
            }
        }
    }

    #[test]
    fn leaves_and_first_leaf_follow_depth_first_a_before_b_order() {
        let mut pane = TestPane::Leaf(0);
        split(&mut pane, 0, Axis::Horizontal, 1);
        split(&mut pane, 1, Axis::Vertical, 2);
        split(&mut pane, 0, Axis::Vertical, 3);
        assert_eq!(pane.leaves(), vec![0, 3, 1, 2]);
        assert_eq!(pane.first_leaf(), Some(0));
    }

    #[test]
    fn leaf_matching_or_first_prefers_the_match_then_falls_back_to_first() {
        let mut pane = TestPane::Leaf(0);
        split(&mut pane, 0, Axis::Horizontal, 1);
        split(&mut pane, 1, Axis::Vertical, 2);
        assert_eq!(pane.leaves(), vec![0, 1, 2]);

        assert_eq!(pane.leaf_matching_or_first(is(2)), Some(2));
        assert_eq!(pane.leaf_matching_or_first(is(1)), Some(1));
        assert_eq!(pane.leaf_matching_or_first(is(99)), Some(0));
        assert_eq!(TestPane::Empty.leaf_matching_or_first(is(0)), None);
    }

    #[test]
    fn a_zoom_is_only_worth_marking_while_it_covers_something() {
        let mut pane = TestPane::Leaf(0);
        assert!(
            !pane.zoom_hides_siblings(is(0)),
            "zooming the only pane covers nothing"
        );

        split(&mut pane, 0, Axis::Horizontal, 1);
        assert!(pane.zoom_hides_siblings(is(0)));
        assert!(pane.zoom_hides_siblings(is(1)));
        assert!(
            !pane.zoom_hides_siblings(is(99)),
            "a zoom whose pane has exited is not a zoom"
        );
        assert!(!TestPane::Empty.zoom_hides_siblings(is(0)));
    }

    #[test]
    fn closing_the_root_leaf_defers_removal_to_the_caller() {
        let mut pane = TestPane::Leaf(7);
        assert!(matches!(
            pane.close_leaf_where(&is(7)),
            CloseOutcome::RemoveSelf
        ));
        assert!(matches!(pane, Pane::Leaf(7)));
    }

    #[test]
    fn closing_first_child_promotes_second_child_to_root() {
        let mut pane = TestPane::Leaf(0);
        split(&mut pane, 0, Axis::Horizontal, 1);
        assert!(matches!(
            pane.close_leaf_where(&is(0)),
            CloseOutcome::Collapsed
        ));
        assert!(matches!(pane, Pane::Leaf(1)));
    }

    #[test]
    fn closing_second_child_promotes_first_child_to_root() {
        let mut pane = TestPane::Leaf(0);
        split(&mut pane, 0, Axis::Horizontal, 1);
        assert!(matches!(
            pane.close_leaf_where(&is(1)),
            CloseOutcome::Collapsed
        ));
        assert!(matches!(pane, Pane::Leaf(0)));
    }

    #[test]
    fn closing_nested_leaf_collapses_only_its_parent_split() {
        let mut pane = TestPane::split_node(
            Axis::Horizontal,
            0.3,
            Pane::Leaf(1),
            Pane::split_node(Axis::Vertical, 0.7, Pane::Leaf(2), Pane::Leaf(3)),
        );
        assert!(matches!(
            pane.close_leaf_where(&is(2)),
            CloseOutcome::Collapsed
        ));
        match &pane {
            Pane::Split {
                axis, a, b, ratio, ..
            } => {
                assert!(matches!(axis, Axis::Horizontal));
                assert_eq!(
                    ratio.get(),
                    0.3,
                    "outer split ratio must survive the collapse"
                );
                assert!(matches!(**a, Pane::Leaf(1)));
                assert!(matches!(**b, Pane::Leaf(3)));
            }
            _ => panic!("outer split must survive an inner collapse"),
        }
        assert_well_formed(&pane);
    }

    #[test]
    fn closing_a_leaf_promotes_entire_sibling_subtree() {
        let mut pane = TestPane::split_node(
            Axis::Horizontal,
            0.5,
            Pane::split_node(Axis::Vertical, 0.7, Pane::Leaf(1), Pane::Leaf(2)),
            Pane::Leaf(3),
        );
        assert!(matches!(
            pane.close_leaf_where(&is(3)),
            CloseOutcome::Collapsed
        ));
        match &pane {
            Pane::Split {
                axis, a, b, ratio, ..
            } => {
                assert!(matches!(axis, Axis::Vertical));
                assert_eq!(ratio.get(), 0.7, "promoted subtree must keep its own ratio");
                assert!(matches!(**a, Pane::Leaf(1)));
                assert!(matches!(**b, Pane::Leaf(2)));
            }
            _ => panic!("sibling subtree should have been promoted to the root"),
        }
        assert_well_formed(&pane);
    }

    #[test]
    fn close_reports_not_found_and_leaves_tree_untouched() {
        let mut pane = TestPane::Leaf(0);
        split(&mut pane, 0, Axis::Horizontal, 1);
        assert!(matches!(
            pane.close_leaf_where(&is(99)),
            CloseOutcome::NotFound
        ));
        assert_eq!(pane.leaves(), vec![0, 1]);
        assert_well_formed(&pane);
    }

    #[test]
    fn close_removes_only_first_match_in_traversal_order() {
        let mut pane = TestPane::Leaf(0);
        split(&mut pane, 0, Axis::Horizontal, 1);
        split(&mut pane, 1, Axis::Vertical, 2);
        assert!(matches!(
            pane.close_leaf_where(&|_| true),
            CloseOutcome::Collapsed
        ));
        assert_eq!(pane.leaves(), vec![1, 2]);
        assert_well_formed(&pane);
    }

    #[test]
    fn deep_split_close_sequence_preserves_invariants_and_leaf_order() {
        enum Op {
            Split(u32, Axis, u32),
            Close(u32),
        }
        use Op::*;
        let script = [
            Split(0, Axis::Horizontal, 1),
            Split(1, Axis::Vertical, 2),
            Split(0, Axis::Vertical, 3),
            Split(2, Axis::Horizontal, 4),
            Split(3, Axis::Horizontal, 5),
            Close(1),
            Close(0),
            Close(4),
            Split(2, Axis::Vertical, 6),
            Close(5),
            Close(3),
            Close(6),
        ];

        let mut pane = TestPane::Leaf(0);
        let mut model = vec![0u32];
        for op in script {
            match op {
                Split(target, axis, new) => {
                    split(&mut pane, target, axis, new);
                    let at = model.iter().position(|&v| v == target).unwrap();
                    model.insert(at + 1, new);
                }
                Close(target) => {
                    assert!(
                        matches!(pane.close_leaf_where(&is(target)), CloseOutcome::Collapsed),
                        "closing {target} should collapse a split"
                    );
                    model.retain(|&v| v != target);
                }
            }
            assert_well_formed(&pane);
            assert_eq!(pane.leaves(), model, "tree leaves diverged from the model");
        }
    }

    #[test]
    fn closing_down_to_the_last_pane_hits_remove_self_boundary() {
        let mut pane = TestPane::Leaf(0);
        split(&mut pane, 0, Axis::Horizontal, 1);
        split(&mut pane, 1, Axis::Vertical, 2);
        split(&mut pane, 0, Axis::Vertical, 3);

        while pane.leaves().len() > 1 {
            let target = pane.first_leaf().unwrap();
            assert!(matches!(
                pane.close_leaf_where(&is(target)),
                CloseOutcome::Collapsed
            ));
            assert_well_formed(&pane);
        }

        let last = pane.first_leaf().unwrap();
        assert!(matches!(
            pane.close_leaf_where(&is(last)),
            CloseOutcome::RemoveSelf
        ));
        assert!(
            matches!(pane, Pane::Leaf(_)),
            "last pane is dropped by the caller, not the tree"
        );
    }

    #[test]
    fn empty_placeholder_ignores_all_operations() {
        let mut pane: TestPane = Pane::Empty;
        assert!(pane.leaves().is_empty());
        assert_eq!(pane.first_leaf(), None);
        assert!(matches!(
            pane.close_leaf_where(&is(0)),
            CloseOutcome::NotFound
        ));
        assert!(matches!(pane, Pane::Empty));
    }

    fn rect_of(pane: &TestPane, id: u32) -> Rect {
        pane.leaf_rects()
            .into_iter()
            .find(|(v, _)| *v == id)
            .map(|(_, r)| r)
            .unwrap()
    }

    fn assert_rect(got: Rect, want: Rect) {
        let close = |a: f32, b: f32| (a - b).abs() < 1e-5;
        assert!(
            close(got.x, want.x)
                && close(got.y, want.y)
                && close(got.w, want.w)
                && close(got.h, want.h),
            "rect {got:?} != {want:?}"
        );
    }

    #[test]
    fn leaf_rects_tile_the_unit_square_with_nested_ratios() {
        let pane = TestPane::split_node(
            Axis::Horizontal,
            0.25,
            Pane::Leaf(0),
            TestPane::split_node(Axis::Vertical, 0.6, Pane::Leaf(1), Pane::Leaf(2)),
        );
        assert_rect(
            rect_of(&pane, 0),
            Rect {
                x: 0.0,
                y: 0.0,
                w: 0.25,
                h: 1.0,
            },
        );
        assert_rect(
            rect_of(&pane, 1),
            Rect {
                x: 0.25,
                y: 0.0,
                w: 0.75,
                h: 0.6,
            },
        );
        assert_rect(
            rect_of(&pane, 2),
            Rect {
                x: 0.25,
                y: 0.6,
                w: 0.75,
                h: 0.4,
            },
        );
        assert_eq!(
            pane.leaf_rects()
                .iter()
                .map(|(v, _)| *v)
                .collect::<Vec<_>>(),
            pane.leaves()
        );
    }

    #[test]
    fn neighbor_in_direction_finds_the_adjacent_pane() {
        let mut pane = TestPane::Leaf(0);
        split(&mut pane, 0, Axis::Horizontal, 1);
        let idx = |id: u32| pane.leaves().iter().position(|v| *v == id).unwrap();
        assert_eq!(pane.neighbor_in_direction(idx(0), Dir::Right), Some(idx(1)));
        assert_eq!(pane.neighbor_in_direction(idx(1), Dir::Left), Some(idx(0)));
        assert_eq!(pane.neighbor_in_direction(idx(0), Dir::Up), None);
        assert_eq!(pane.neighbor_in_direction(idx(1), Dir::Right), None);
    }

    #[test]
    fn neighbor_in_direction_prefers_the_largest_overlap() {
        let pane = TestPane::split_node(
            Axis::Horizontal,
            0.5,
            Pane::Leaf(0),
            TestPane::split_node(Axis::Vertical, 0.7, Pane::Leaf(1), Pane::Leaf(2)),
        );
        let idx = |id: u32| pane.leaves().iter().position(|v| *v == id).unwrap();
        assert_eq!(pane.neighbor_in_direction(idx(0), Dir::Right), Some(idx(1)));
    }

    /// The layout from #738: one full-height pane facing a stack of two.
    fn t_junction() -> TestPane {
        TestPane::split_node(
            Axis::Horizontal,
            0.5,
            Pane::Leaf(0),
            TestPane::split_node(Axis::Vertical, 0.5, Pane::Leaf(4), Pane::Leaf(6)),
        )
    }

    #[test]
    fn reversing_a_move_at_a_t_junction_returns_to_where_it_started() {
        let pane = t_junction();
        let idx = |id: u32| pane.leaves().iter().position(|v| *v == id).unwrap();
        assert_eq!(
            pane.focus_target_in_direction(idx(6), Dir::Left, None),
            Some(idx(0))
        );
        // Geometry alone ties on overlap here and hands back the top pane.
        assert_eq!(pane.neighbor_in_direction(idx(0), Dir::Right), Some(idx(4)));
        assert_eq!(
            pane.focus_target_in_direction(idx(0), Dir::Right, Some(idx(6))),
            Some(idx(6))
        );
        assert_eq!(
            pane.focus_target_in_direction(idx(0), Dir::Right, Some(idx(4))),
            Some(idx(4))
        );
    }

    #[test]
    fn a_recorded_pane_the_layout_moved_on_from_falls_back_to_geometry() {
        let pane = t_junction();
        let idx = |id: u32| pane.leaves().iter().position(|v| *v == id).unwrap();
        // Gone entirely: the caller maps a missing pane to no index at all, and
        // an index the tree no longer has must not resolve to whoever took it.
        assert_eq!(
            pane.focus_target_in_direction(idx(0), Dir::Right, None),
            Some(idx(4))
        );
        assert_eq!(
            pane.focus_target_in_direction(idx(0), Dir::Right, Some(99)),
            Some(idx(4))
        );
        // Still there, but no longer reachable that way: splitting the tall
        // pane leaves its top half facing only the top of the stack.
        let mut pane = t_junction();
        split(&mut pane, 0, Axis::Vertical, 1);
        let idx = |id: u32| pane.leaves().iter().position(|v| *v == id).unwrap();
        assert!(!pane.is_adjacent_in_direction(idx(0), idx(6), Dir::Right));
        assert_eq!(
            pane.focus_target_in_direction(idx(0), Dir::Right, Some(idx(6))),
            Some(idx(4))
        );
        // And the direction still has to match: the pane below is never the
        // answer to a move right, however recently focus came from there.
        assert_eq!(
            pane.focus_target_in_direction(idx(0), Dir::Right, Some(idx(1))),
            Some(idx(4))
        );
        assert_eq!(
            pane.focus_target_in_direction(idx(0), Dir::Right, Some(idx(0))),
            Some(idx(4))
        );
    }

    /// Two steps out and two back is the same walk the reverse of a single move
    /// is, and it has to end where it started for the same reason. Replays the
    /// bookkeeping `focus_pane_dir` does — each move recorded against the pane
    /// it landed on — over the layout that breaks it: three columns whose last
    /// one is a stack, so the second move back is the one geometry cannot call.
    #[test]
    fn a_walk_of_two_steps_comes_back_to_the_pane_it_started_from() {
        // 0 | 1 | (2 over 3).
        let pane = TestPane::split_node(
            Axis::Horizontal,
            1.0 / 3.0,
            Pane::Leaf(0),
            TestPane::split_node(
                Axis::Horizontal,
                0.5,
                Pane::Leaf(1),
                TestPane::split_node(Axis::Vertical, 0.5, Pane::Leaf(2), Pane::Leaf(3)),
            ),
        );
        let idx = |id: u32| pane.leaves().iter().position(|v| *v == id).unwrap();
        // Geometry alone ties on overlap out of the middle column and answers
        // with the top of the stack, whichever member the walk set off from.
        assert_eq!(pane.neighbor_in_direction(idx(1), Dir::Right), Some(idx(2)));

        let mut origin: std::collections::HashMap<(usize, Dir), usize> =
            std::collections::HashMap::new();
        let mut at = idx(3);
        for dir in [Dir::Left, Dir::Left, Dir::Right, Dir::Right] {
            let back = origin.get(&(at, dir)).copied();
            let to = pane
                .focus_target_in_direction(at, dir, back)
                .expect("a neighbour that way");
            origin.insert((to, dir.opposite()), at);
            at = to;
        }
        assert_eq!(
            at,
            idx(3),
            "the second move back must return to the bottom of the stack too"
        );
    }

    #[test]
    fn a_remembered_pane_further_off_never_steps_over_the_one_between() {
        // Three equal full-height columns, 0 | 1 | 2.
        let pane = TestPane::split_node(
            Axis::Horizontal,
            1.0 / 3.0,
            Pane::Leaf(0),
            TestPane::split_node(Axis::Horizontal, 0.5, Pane::Leaf(1), Pane::Leaf(2)),
        );
        let idx = |id: u32| pane.leaves().iter().position(|v| *v == id).unwrap();
        // Focus reaches 1 by moving left off 2, then leaves for 0 by a click or
        // a cycle — neither of which records anything, so the origin still
        // names 2 when the move back to the right happens from 0.
        assert!(pane.is_adjacent_in_direction(idx(1), idx(2), Dir::Right));
        assert!(!pane.is_adjacent_in_direction(idx(0), idx(2), Dir::Right));
        // 2 does lie to the right of 0 with a full edge in common; only being
        // farther off than 1 disqualifies it.
        assert!(adjacency(rect_of(&pane, 0), rect_of(&pane, 2), Dir::Right).is_some());
        assert_eq!(
            pane.focus_target_in_direction(idx(0), Dir::Right, Some(idx(2))),
            Some(idx(1)),
            "a move right must land on the next column, not skip it"
        );
    }

    #[test]
    fn resize_grows_the_focused_pane_from_either_side() {
        let build = || TestPane::split_node(Axis::Horizontal, 0.5, Pane::Leaf(0), Pane::Leaf(1));
        let ratio = |p: &TestPane| match p {
            Pane::Split { ratio, .. } => ratio.get(),
            _ => unreachable!(),
        };
        let p = build();
        assert!(p.resize_focused(&is(0), Dir::Right, 0.05));
        assert!((ratio(&p) - 0.55).abs() < 1e-6);
        let p = build();
        assert!(p.resize_focused(&is(1), Dir::Right, 0.05));
        assert!((ratio(&p) - 0.45).abs() < 1e-6);
        let p = build();
        assert!(p.resize_focused(&is(0), Dir::Left, 0.05));
        assert!((ratio(&p) - 0.45).abs() < 1e-6);
    }

    #[test]
    fn resize_without_a_matching_axis_is_a_noop() {
        let pane = TestPane::split_node(Axis::Horizontal, 0.5, Pane::Leaf(0), Pane::Leaf(1));
        assert!(!pane.resize_focused(&is(0), Dir::Up, 0.05));
        assert!(!pane.resize_focused(&is(0), Dir::Down, 0.05));
        assert!(!pane.resize_focused(&is(99), Dir::Right, 0.05));
    }

    #[test]
    fn resize_targets_the_nearest_matching_axis_ancestor() {
        let pane = TestPane::split_node(
            Axis::Horizontal,
            0.5,
            Pane::Leaf(0),
            TestPane::split_node(Axis::Horizontal, 0.5, Pane::Leaf(1), Pane::Leaf(2)),
        );
        assert!(pane.resize_focused(&is(1), Dir::Right, 0.05));
        match &pane {
            Pane::Split { ratio, b, .. } => {
                assert!(
                    (ratio.get() - 0.5).abs() < 1e-6,
                    "outer split must not move"
                );
                match &**b {
                    Pane::Split { ratio, .. } => {
                        assert!(
                            (ratio.get() - 0.55).abs() < 1e-6,
                            "inner split should grow 1"
                        );
                    }
                    _ => unreachable!(),
                }
            }
            _ => unreachable!(),
        }
    }

    fn grid() -> TestPane {
        // 0 1
        // 2 3
        TestPane::split_node(
            Axis::Vertical,
            0.5,
            TestPane::split_node(Axis::Horizontal, 0.5, Pane::Leaf(0), Pane::Leaf(1)),
            TestPane::split_node(Axis::Horizontal, 0.5, Pane::Leaf(2), Pane::Leaf(3)),
        )
    }

    /// A drop zone is read off the rectangles and carried out against the
    /// leaves, so the two have to be the same panes in the same order.
    #[test]
    fn leaf_rects_come_back_in_the_order_the_leaves_do() {
        let pane = TestPane::split_node(
            Axis::Horizontal,
            0.25,
            TestPane::split_node(Axis::Vertical, 0.5, Pane::Leaf(0), Pane::Leaf(1)),
            TestPane::split_node(
                Axis::Horizontal,
                0.5,
                Pane::Leaf(2),
                TestPane::split_node(Axis::Vertical, 0.5, Pane::Leaf(3), Pane::Leaf(4)),
            ),
        );
        let ordered: Vec<u32> = pane.leaf_rects().into_iter().map(|(v, _)| v).collect();
        assert_eq!(ordered, pane.leaves());
    }

    #[test]
    fn swapping_two_leaves_trades_their_places_by_identity() {
        let mut pane = grid();
        assert!(pane.swap_leaves_where(&is(0), &is(3)));
        assert_eq!(pane.leaves(), vec![3, 1, 2, 0]);
        assert!(!pane.swap_leaves_where(&is(0), &is(99)));
        assert_well_formed(&pane);
    }

    #[test]
    fn swap_leaf_indices_trades_payloads_in_place() {
        let mut pane = TestPane::Leaf(0);
        split(&mut pane, 0, Axis::Horizontal, 1);
        split(&mut pane, 1, Axis::Vertical, 2);
        split(&mut pane, 0, Axis::Vertical, 3);
        assert_eq!(pane.leaves(), vec![0, 3, 1, 2]);
        assert!(pane.swap_leaf_indices(0, 2));
        assert_eq!(pane.leaves(), vec![1, 3, 0, 2]);
        assert_well_formed(&pane);
        assert!(!pane.swap_leaf_indices(1, 1));
        assert!(!pane.swap_leaf_indices(0, 99));
        assert_eq!(pane.leaves(), vec![1, 3, 0, 2]);
    }
}
