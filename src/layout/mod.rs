//! Window layout logic.
//!
//! Niri implements scrollable tiling with dynamic workspaces. The scrollable tiling is mostly
//! orthogonal to any particular workspace system, though outputs living in separate coordinate
//! spaces suggest per-output workspaces.
//!
//! I chose a dynamic workspace system because I think it works very well. In particular, it works
//! naturally across outputs getting added and removed, since workspaces can move between outputs
//! as necessary.
//!
//! In the layout, one output (the first one to be added) is designated as *primary*. This is where
//! workspaces from disconnected outputs will move. Currently, the primary output has no other
//! distinction from other outputs.
//!
//! Where possible, niri tries to follow these principles with regards to outputs:
//!
//! 1. Disconnecting and reconnecting the same output must not change the layout.
//!    * This includes both secondary outputs and the primary output.
//! 2. Connecting an output must not change the layout for any workspaces that were never on that
//!    output.
//!
//! Therefore, we implement the following logic: every workspace keeps track of its ordered
//! original output candidates. When an output disconnects, its workspaces move to the first
//! connected candidate or the (potentially new) primary output. When a higher-priority candidate
//! connects, matching workspaces move to it.
//!
//! In order to avoid surprising behavior, if the user creates or moves any new windows onto a
//! workspace, it forgets its original output, and its current output becomes its original output.
//! Imagine a scenario: the user works with a laptop and a monitor at home, then takes their laptop
//! with them, disconnecting the monitor, and keeps working as normal, using the second monitor's
//! workspace just like any other. Then they come back, reconnect the second monitor, and now we
//! don't want an unassuming workspace to end up on it.

use std::collections::HashMap;
use std::mem;
use std::rc::Rc;
use std::time::Duration;

use monitor::{InsertHint, InsertPosition, InsertWorkspace, MonitorAddWindowTarget};
use niri_config::utils::MergeWith as _;
use niri_config::{
    BlockOutFrom, Config, CornerRadius, LayoutPart, PresetSize, Workspace as WorkspaceConfig,
    WorkspaceReference, ZoomMovementMode,
};
use niri_ipc::{ColumnDisplay, PositionChange, SizeChange, WindowLayout};
use scrolling::{Column, ColumnWidth, WindowHeight};
use smithay::backend::renderer::element::surface::WaylandSurfaceRenderElement;
use smithay::backend::renderer::element::utils::RescaleRenderElement;
use smithay::backend::renderer::element::{Kind, NamespacedElement};
use smithay::backend::renderer::gles::{GlesRenderer, GlesTexture};
use smithay::backend::renderer::Color32F;
use smithay::output::{self, Output};
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::{Logical, Point, Rectangle, Scale, Serial, Size, Transform};
use tile::{Tile, TileRenderElement};
use workspace::{WorkspaceAddWindowTarget, WorkspaceId};

pub use self::monitor::MonitorRenderElement;
use self::monitor::{Monitor, WorkspaceSwitch};
use self::workspace::{OutputId, Workspace};
use crate::animation::{Animation, Clock};
use crate::input::swipe_tracker::SwipeTracker;
use crate::layout::scrolling::ScrollDirection;
use crate::niri_render_elements;
use crate::render_helpers::background_effect::BackgroundEffectElement;
use crate::render_helpers::clipped_surface::ClippedSurfaceRenderElement;
use crate::render_helpers::offscreen::OffscreenData;
use crate::render_helpers::renderer::NiriRenderer;
use crate::render_helpers::scaled_surface::NamespacedScaledTransformedWaylandSurfaceRenderElement;
use crate::render_helpers::snapshot::RenderSnapshot;
use crate::render_helpers::solid_color::{SolidColorBuffer, SolidColorRenderElement};
use crate::render_helpers::texture::TextureBuffer;
use crate::render_helpers::xray::{Xray, XrayPos};
use crate::render_helpers::{BakedBuffer, RenderCtx};
use crate::rubber_band::RubberBand;
use crate::utils::transaction::{Transaction, TransactionBlocker};
use crate::utils::{
    ensure_min_max_size_maybe_zero, output_matches_name, output_size,
    round_logical_in_physical_max1, ResizeEdge,
};
use crate::window::ResolvedWindowRules;
pub use crate::zoom::OutputZoomState;
use crate::zoom::{
    compute_focal_for_cursor, compute_focal_for_on_edge_anchor, compute_on_edge_cursor_anchor,
};

pub mod closing_window;
pub mod floating;
pub mod focus_ring;
pub mod insert_hint_element;
pub mod monitor;
pub mod opening_window;
pub mod scrolling;
pub mod shadow;
pub mod tab_indicator;
pub mod tile;
pub mod workspace;

#[cfg(test)]
mod tests;

/// Size changes up to this many pixels don't animate.
pub const RESIZE_ANIMATION_THRESHOLD: f64 = 10.;

/// Pointer needs to move this far to pull a window from the layout.
const INTERACTIVE_MOVE_START_THRESHOLD: f64 = 256. * 256.;

/// Opacity of interactively moved tiles targeting the scrolling layout.
const INTERACTIVE_MOVE_ALPHA: f64 = 0.75;

/// Distance from the hinted or centered position on each axis at which Ctrl enables snapping.
const FLOATING_MOVE_SNAP_THRESHOLD: f64 = 32.;

const FLOATING_MOVE_HINT_OUTLINE_WIDTH: f64 = 2.;
const FLOATING_MOVE_HINT_CENTER_MARKER_LENGTH: f64 = 16.;
const FLOATING_MOVE_HINT_CENTER_MARKER_WIDTH: f64 = 2.;

const FLOATING_MOVE_HINT_OUTLINE_COLOR: Color32F = Color32F::new(0.72, 0.72, 0.72, 0.65);
const FLOATING_MOVE_HINT_CENTER_COLOR: Color32F = Color32F::new(0.86, 0.86, 0.86, 0.75);

/// Amount of touchpad movement to toggle the overview.
const OVERVIEW_GESTURE_MOVEMENT: f64 = 300.;

const OVERVIEW_GESTURE_RUBBER_BAND: RubberBand = RubberBand {
    stiffness: 0.5,
    limit: 0.05,
};

pub const ZOOM_GESTURE_RUBBER_BAND: RubberBand = RubberBand {
    stiffness: 0.5,
    limit: 0.05,
};

/// Size-relative units.
pub struct SizeFrac;

niri_render_elements! {
    LayoutElementRenderElement<R> => {
        Wayland = WaylandSurfaceRenderElement<R>,
        NamespacedWayland = NamespacedElement<WaylandSurfaceRenderElement<R>>,
        MirrorScaledWayland = NamespacedScaledTransformedWaylandSurfaceRenderElement<R>,
        MirrorScaledClippedWayland = ClippedSurfaceRenderElement<R, NamespacedScaledTransformedWaylandSurfaceRenderElement<R>>,
        SolidColor = SolidColorRenderElement,
        BackgroundEffect = BackgroundEffectElement,
    }
}

pub type LayoutElementRenderSnapshot =
    RenderSnapshot<BakedBuffer<TextureBuffer<GlesTexture>>, BakedBuffer<SolidColorBuffer>>;

niri_render_elements! {
    InteractiveMoveRenderElement<R> => {
        Tile = RescaleRenderElement<TileRenderElement<R>>,
        SolidColor = SolidColorRenderElement,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SizingMode {
    Normal,
    Maximized,
    Fullscreen,
}

pub trait LayoutElement {
    /// Type that can be used as a unique ID of this element.
    type Id: PartialEq + std::fmt::Debug + Clone;

    /// Unique ID of this element.
    fn id(&self) -> &Self::Id;

    /// Updates the config for the element.
    fn update_config(&mut self, blur_config: niri_config::Blur) {
        let _ = blur_config;
    }

    /// Visual size of the element.
    ///
    /// This is what the user would consider the size, i.e. excluding CSD shadows and whatnot.
    /// Corresponds to the Wayland window geometry size.
    fn size(&self) -> Size<i32, Logical>;

    /// Returns the location of the element's buffer relative to the element's visual geometry.
    ///
    /// I.e. if the element has CSD shadows, its buffer location will have negative coordinates.
    fn buf_loc(&self) -> Point<i32, Logical>;

    /// Checks whether a point is in the element's input region.
    ///
    /// The point is relative to the element's visual geometry.
    fn is_in_input_region(&self, point: Point<f64, Logical>) -> bool;

    /// Renders the element at the given visual location.
    ///
    /// The element should be rendered in such a way that its visual geometry ends up at the given
    /// location.
    fn render<R: NiriRenderer>(
        &self,
        mut ctx: RenderCtx<R>,
        location: Point<f64, Logical>,
        scale: Scale<f64>,
        alpha: f32,
        xray_pos: XrayPos,
        push: &mut dyn FnMut(LayoutElementRenderElement<R>),
    ) {
        self.render_popups(ctx.r(), location, scale, alpha, xray_pos, push);
        self.render_normal(ctx.r(), location, scale, alpha, push);
    }

    /// Renders the non-popup parts of the element.
    fn render_normal<R: NiriRenderer>(
        &self,
        ctx: RenderCtx<R>,
        location: Point<f64, Logical>,
        scale: Scale<f64>,
        alpha: f32,
        push: &mut dyn FnMut(LayoutElementRenderElement<R>),
    ) {
        let _ = (ctx, location, scale, alpha, push);
    }

    /// Renders the non-popup parts of the element as if its visual size were `size`.
    ///
    /// This is used for synchronous resize animations where the element can draw both the old and
    /// the new size live without waiting for a client commit.
    fn render_normal_with_size<R: NiriRenderer>(
        &self,
        ctx: RenderCtx<R>,
        location: Point<f64, Logical>,
        size: Size<f64, Logical>,
        scale: Scale<f64>,
        alpha: f32,
        push: &mut dyn FnMut(LayoutElementRenderElement<R>),
    ) {
        let _ = size;
        self.render_normal(ctx, location, scale, alpha, push);
    }

    /// Renders the popups of the element.
    fn render_popups<R: NiriRenderer>(
        &self,
        ctx: RenderCtx<R>,
        location: Point<f64, Logical>,
        scale: Scale<f64>,
        alpha: f32,
        xray_pos: XrayPos,
        push: &mut dyn FnMut(LayoutElementRenderElement<R>),
    ) {
        let _ = (ctx, location, scale, alpha, xray_pos, push);
    }

    /// Renders the background effect behind the main surface of the element.
    fn render_background_effect(
        &self,
        _ctx: RenderCtx<GlesRenderer>,
        _geometry: Rectangle<f64, Logical>,
        _scale: f64,
        _clip_to_geometry: bool,
        _surface_anim_scale: Scale<f64>,
        _radius: CornerRadius,
        _xray_pos: XrayPos,
        _push: &mut dyn FnMut(BackgroundEffectElement),
    ) {
    }

    /// Requests the element to change its size.
    ///
    /// The size request is stored and will be continuously sent to the element on any further
    /// state changes.
    fn request_size(
        &mut self,
        size: Size<i32, Logical>,
        mode: SizingMode,
        animate: bool,
        transaction: Option<Transaction>,
    );

    /// Requests the element to change size once, clearing the request afterwards.
    fn request_size_once(&mut self, size: Size<i32, Logical>, animate: bool) {
        self.request_size(size, SizingMode::Normal, animate, None);
    }

    fn min_size(&self) -> Size<i32, Logical>;
    fn max_size(&self) -> Size<i32, Logical>;
    fn is_wl_surface(&self, wl_surface: &WlSurface) -> bool;
    fn has_ssd(&self) -> bool;
    fn set_preferred_scale_transform(&self, scale: output::Scale, transform: Transform);
    fn output_enter(&self, output: &Output);
    fn output_leave(&self, output: &Output);
    fn set_offscreen_data(&self, data: Option<OffscreenData>);
    fn set_activated(&mut self, active: bool);
    fn set_active_in_column(&mut self, active: bool);
    fn set_floating(&mut self, floating: bool);
    fn set_sticky(&mut self, sticky: bool);
    fn set_bounds(&self, bounds: Size<i32, Logical>);
    fn is_ignoring_opacity_window_rule(&self) -> bool;
    fn effective_cursor_capture_rule(&self) -> Option<bool> {
        self.rules().cursor_capture
    }
    fn effective_block_out_from(&self) -> Option<BlockOutFrom> {
        self.rules().block_out_from
    }

    fn is_urgent(&self) -> bool;

    fn configure_intent(&self) -> ConfigureIntent;
    fn send_pending_configure(&mut self);

    /// The element's current sizing mode.
    ///
    /// This will *not* switch immediately after a [`LayoutElement::request_size()`] call.
    fn sizing_mode(&self) -> SizingMode;

    /// The sizing mode that we're requesting the element to assume.
    ///
    /// This *will* switch immediately after a [`LayoutElement::request_size()`] call.
    fn pending_sizing_mode(&self) -> SizingMode;

    /// Size previously requested through [`LayoutElement::request_size()`].
    fn requested_size(&self) -> Option<Size<i32, Logical>>;

    /// Non-fullscreen size that we expect this window has or will shortly have.
    ///
    /// This can be different from [`requested_size()`](LayoutElement::requested_size()). For
    /// example, for floating windows this will generally return the current window size, rather
    /// than the last size that we requested, since we want floating windows to be able to change
    /// size freely. But not always: if we just requested a floating window to resize and it hasn't
    /// responded to it yet, this will return the newly requested size.
    ///
    /// This function should never return a 0 size component. `None` means there's no known
    /// expected size (for example, the window is fullscreen).
    ///
    /// The default impl is for testing only, it will not preserve the window's own size changes.
    fn expected_size(&self) -> Option<Size<i32, Logical>> {
        if self.sizing_mode().is_fullscreen() {
            return None;
        }

        let mut requested = self.requested_size().unwrap_or_default();
        let current = self.size();
        if requested.w == 0 {
            requested.w = current.w;
        }
        if requested.h == 0 {
            requested.h = current.h;
        }
        Some(requested)
    }

    fn is_windowed_fullscreen(&self) -> bool {
        false
    }
    fn is_pending_windowed_fullscreen(&self) -> bool {
        false
    }
    fn request_windowed_fullscreen(&mut self, value: bool) {
        let _ = value;
    }

    fn is_mirror(&self) -> bool {
        false
    }

    fn mirror_source_id(&self) -> Option<&Self::Id> {
        None
    }

    fn is_mirror_linked(&self) -> bool {
        false
    }

    /// Size that a mirror uses in place of zero size components of a size request.
    fn mirror_normal_size(&self) -> Option<Size<i32, Logical>> {
        None
    }

    fn set_mirror_linked(&mut self, value: bool) {
        let _ = value;
    }

    /// The effective geometry corner radius for this element.
    ///
    /// Returns zero when the element is in windowed fullscreen, since fullscreen windows have
    /// square corners.
    ///
    /// This method only handles windowed fullscreen and not maximized/real fullscreen. This is
    /// because windowed fullscreen is handled by the element itself, whereas other sizing modes
    /// are handled externally by the Tile, so the corner radius changes for those modes is also
    /// handled externally.
    fn geometry_corner_radius(&self) -> CornerRadius {
        let rules = self.rules();

        // When windows think they're fullscreen, they square their corners.
        //
        // However, if the user is clipping the window to geometry, they are likely going for
        // consistent corner radius, and want this radius to remain in windowed fullscreen.
        if self.is_windowed_fullscreen() && rules.clip_to_geometry != Some(true) {
            return CornerRadius::default();
        }

        rules.geometry_corner_radius.unwrap_or_default()
    }

    fn is_child_of(&self, parent: &Self) -> bool;

    fn rules(&self) -> &ResolvedWindowRules;

    /// Runs periodic clean-up tasks.
    fn refresh(&self);

    fn take_animation_snapshot(&mut self) -> Option<LayoutElementRenderSnapshot>;

    fn set_interactive_resize(&mut self, data: Option<InteractiveResizeData>);
    fn cancel_interactive_resize(&mut self);
    fn interactive_resize_data(&self) -> Option<InteractiveResizeData>;

    fn on_commit(&mut self, serial: Serial);
}

#[derive(Debug)]
pub struct Layout<W: LayoutElement> {
    /// Monitors and workspaes in the layout.
    monitor_set: MonitorSet<W>,
    /// Whether the layout should draw as active.
    ///
    /// This normally indicates that the layout has keyboard focus, but not always. E.g. when the
    /// screenshot UI is open, it keeps the layout drawing as active.
    is_active: bool,
    /// Map from monitor name to id of its last active workspace.
    ///
    /// This data is stored upon monitor removal and is used to restore the active workspace when
    /// the monitor is reconnected.
    ///
    /// The workspace id does not necessarily point to a valid workspace. If it doesn't, then it is
    /// simply ignored.
    last_active_workspace_id: HashMap<String, WorkspaceId>,
    /// Sticky windows that were moved to a workspace when the last output was removed.
    ///
    /// They are made sticky again when an output is connected.
    sticky_without_outputs: Vec<W::Id>,
    /// Ongoing interactive move.
    interactive_move: Option<InteractiveMoveState<W>>,
    /// Ongoing drag-and-drop operation.
    dnd: Option<DndData<W>>,
    /// Clock for driving animations.
    clock: Clock,
    /// Time that we last updated render elements for.
    update_render_elements_time: Duration,
    /// Whether the overview is open.
    ///
    /// This is a boolean flag that controls things like where input goes to. The actual animation
    /// is controlled by overview_progress.
    overview_open: bool,
    /// The overview zoom progress.
    overview_progress: Option<OverviewProgress>,
    /// Configurable properties of the layout.
    options: Rc<Options>,
    /// Suppresses linked-mirror routing and fanout during internal sync application.
    applying_linked_mirror_sync: bool,
}

#[derive(Debug)]
enum MonitorSet<W: LayoutElement> {
    /// At least one output is connected.
    Normal {
        /// Connected monitors.
        monitors: Vec<Monitor<W>>,
        /// Index of the primary monitor.
        primary_idx: usize,
        /// Index of the active monitor.
        active_monitor_idx: usize,
    },
    /// No outputs are connected, and these are the workspaces.
    NoOutputs {
        /// The workspaces.
        workspaces: Vec<Workspace<W>>,
    },
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct Options {
    pub layout: niri_config::Layout,
    pub animations: niri_config::Animations,
    pub gestures: niri_config::Gestures,
    pub overview: niri_config::Overview,
    pub blur: niri_config::Blur,
    pub zoom: niri_config::Zoom,
    // Debug flags.
    pub disable_resize_throttling: bool,
    pub disable_transactions: bool,
    pub deactivate_unfocused_windows: bool,
}

#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
enum InteractiveMoveState<W: LayoutElement> {
    /// Initial rubberbanding; the window remains in the layout.
    Starting {
        /// The window we're moving.
        window_id: W::Id,
        /// Current pointer delta from the starting location.
        pointer_delta: Point<f64, Logical>,
        /// Pointer location within the visual window geometry as ratio from geometry size.
        ///
        /// This helps the pointer remain inside the window as it resizes.
        pointer_ratio_within_window: (f64, f64),
    },
    /// Moving; the window is no longer in the layout.
    Moving(InteractiveMoveData<W>),
}

#[derive(Debug)]
struct InteractiveMoveData<W: LayoutElement> {
    /// The window being moved.
    pub(self) tile: Tile<W>,
    /// Output where the window is currently located/rendered.
    pub(self) output: Output,
    /// Current pointer position within output.
    pub(self) pointer_pos_within_output: Point<f64, Logical>,
    /// Window column width.
    pub(self) width: ColumnWidth,
    /// Window height state if the move targets the tiling layout.
    pub(self) height: Option<WindowHeight>,
    /// Whether the window column was full-width.
    pub(self) is_full_width: bool,
    /// Whether the window targets the floating layout.
    pub(self) is_floating: bool,
    /// Whether the window is sticky.
    pub(self) is_sticky: bool,
    /// Pointer location within the visual window geometry as ratio from geometry size.
    ///
    /// This helps the pointer remain inside the window as it resizes.
    pub(self) pointer_ratio_within_window: (f64, f64),
    /// Config overrides for the output where the window is currently located.
    ///
    /// Cached here to be accessible while an output is removed.
    pub(self) output_config: Option<niri_config::LayoutPart>,
    /// Config overrides for the workspace where the window is currently located.
    ///
    /// To avoid sudden window changes when starting an interactive move, it will remember the
    /// config overrides for the workspace where the move originated from. As soon as the window
    /// moves over some different workspace though, this override will reset.
    pub(self) workspace_config: Option<(WorkspaceId, niri_config::LayoutPart)>,
    /// Whether Ctrl is currently held to enable snapping.
    pub(self) snap_enabled: bool,
    /// Optional floating and sticky hint state.
    pub(self) floating_hint: Option<FloatingMoveHint>,
}

#[derive(Debug, Clone, Copy)]
struct FloatingMoveHintGeometry {
    target_rect: Rectangle<f64, Logical>,
    center: Point<f64, Logical>,
    snapped_tile_render_loc: Point<f64, Logical>,
}

#[derive(Debug)]
struct FloatingMoveHint {
    buffers: [SolidColorBuffer; 6],
    rects: [Rectangle<f64, Logical>; 6],
    snapped_tile_render_loc: Point<f64, Logical>,
}

#[derive(Debug)]
pub struct DndData<W: LayoutElement> {
    /// Output where the pointer is currently located.
    output: Output,
    /// Current pointer position within output.
    pointer_pos_within_output: Point<f64, Logical>,
    /// Ongoing DnD hold to activate something.
    hold: Option<DndHold<W>>,
}

#[derive(Debug)]
struct DndHold<W: LayoutElement> {
    /// Time when we started holding on the target.
    start_time: Duration,
    target: DndHoldTarget<W::Id>,
}

#[derive(Debug, PartialEq, Eq)]
enum DndHoldTarget<WindowId> {
    Window(WindowId),
    Workspace(WorkspaceId),
}

#[derive(Debug, Clone, Copy)]
pub struct InteractiveResizeData {
    pub(self) edges: ResizeEdge,
}

#[derive(Debug, Clone, Copy)]
pub enum ConfigureIntent {
    /// A configure is not needed (no changes to server pending state).
    NotNeeded,
    /// A configure is throttled (due to resizing too fast for example).
    Throttled,
    /// Can send the configure if it isn't throttled externally (only size changed).
    CanSend,
    /// Should send the configure regardless of external throttling (something other than size
    /// changed).
    ShouldSend,
}

/// Tile that was just removed from the layout.
pub struct RemovedTile<W: LayoutElement> {
    tile: Tile<W>,
    /// Width of the column the tile was in.
    width: ColumnWidth,
    /// Height state of the tile if it was in tiling layout.
    height: Option<WindowHeight>,
    /// Whether the column the tile was in was full-width.
    is_full_width: bool,
    /// Whether the tile was floating.
    is_floating: bool,
    /// Whether the tile was sticky.
    is_sticky: bool,
}

#[derive(Debug, Clone)]
pub(super) enum StickyRestorePosition {
    Floating,
    Tiling { column_idx: usize, tile_idx: usize },
}

#[derive(Debug, Clone)]
pub(super) struct StickyRestoreInfo<WindowId> {
    workspace_id: WorkspaceId,
    position: StickyRestorePosition,
    /// Another window that shared the tiling column, if any.
    ///
    /// The window is restored into this window's column if it's still around.
    column_mate: Option<WindowId>,
}

#[derive(Debug, Clone)]
pub(super) struct MirrorSourceSnapshot<WindowId> {
    width: Option<ColumnWidth>,
    height: Option<WindowHeight>,
    is_full_width: bool,
    is_floating: bool,
    is_sticky: bool,
    floating_window_size: Option<Size<i32, Logical>>,
    is_pending_fullscreen: bool,
    is_pending_maximized: bool,
    is_windowed_fullscreen: bool,
    restore_to_floating: bool,
    sticky_restore_info: Option<StickyRestoreInfo<WindowId>>,
}

impl<WindowId> MirrorSourceSnapshot<WindowId> {
    /// Converts the column width into a window width preset.
    ///
    /// `ColumnWidth::Fixed` includes the borders while `PresetSize::Fixed` is the window width,
    /// so `border_width` (zero when borders are off) is subtracted for fixed widths.
    fn width_as_preset_size(&self, border_width: f64) -> Option<PresetSize> {
        self.width.map(|width| match width {
            ColumnWidth::Proportion(proportion) => PresetSize::Proportion(proportion),
            ColumnWidth::Fixed(fixed) => {
                PresetSize::Fixed((fixed - border_width * 2.).round().max(1.) as i32)
            }
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum LinkedMirrorPlacementSnapshot {
    Floating {
        size: Size<i32, Logical>,
    },
    Tiling {
        width: ColumnWidth,
        is_full_width: bool,
        height: WindowHeight,
    },
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct LinkedMirrorStateSnapshot {
    placement: LinkedMirrorPlacementSnapshot,
    is_sticky: bool,
    is_pending_fullscreen: bool,
    is_pending_maximized: bool,
    is_windowed_fullscreen: bool,
    restore_to_floating: bool,
}

impl LinkedMirrorStateSnapshot {
    fn is_floating(&self) -> bool {
        matches!(
            self.placement,
            LinkedMirrorPlacementSnapshot::Floating { .. }
        )
    }
}

/// Whether to activate a newly added window.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum ActivateWindow {
    /// Activate unconditionally.
    Yes,
    /// Activate based on heuristics.
    #[default]
    Smart,
    /// Do not activate.
    No,
}

/// Where to put a newly added window.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum AddWindowTarget<'a, W: LayoutElement> {
    /// No particular preference.
    #[default]
    Auto,
    /// On this output.
    Output(&'a Output),
    /// On this workspace.
    Workspace(WorkspaceId),
    /// Next to this existing window.
    NextTo(&'a W::Id),
}

/// Type of the window hit from `window_under()`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum HitType {
    /// The hit is within a window's input region and can be used for sending events to it.
    Input {
        /// Position of the window's buffer.
        win_pos: Point<f64, Logical>,
    },
    /// The hit can activate a window, but it is not in the input region so cannot send events.
    ///
    /// For example, this could be clicking on a tile border outside the window.
    Activate {
        /// Whether the hit was on the tab indicator.
        is_tab_indicator: bool,
    },
}

#[derive(Debug)]
enum OverviewProgress {
    Animation(Animation),
    Gesture(OverviewGesture),
    Open,
}

#[derive(Debug)]
struct OverviewGesture {
    tracker: SwipeTracker,
    /// Start point.
    start: f64,
    /// Current progress.
    value: f64,
}

/// Layer of windows to render.
#[derive(Clone, Copy)]
pub enum RenderLayer {
    Normal,
    /// Windows currently moving between workspaces.
    MovingBetweenWorkspaces,
}

impl SizingMode {
    #[must_use]
    pub fn is_normal(&self) -> bool {
        matches!(self, Self::Normal)
    }

    #[must_use]
    pub fn is_fullscreen(&self) -> bool {
        matches!(self, Self::Fullscreen)
    }

    #[must_use]
    pub fn is_maximized(&self) -> bool {
        matches!(self, Self::Maximized)
    }
}

impl<W: LayoutElement> InteractiveMoveState<W> {
    fn moving(&self) -> Option<&InteractiveMoveData<W>> {
        match self {
            InteractiveMoveState::Moving(move_) => Some(move_),
            _ => None,
        }
    }

    fn moving_mut(&mut self) -> Option<&mut InteractiveMoveData<W>> {
        match self {
            InteractiveMoveState::Moving(move_) => Some(move_),
            _ => None,
        }
    }
}

impl<W: LayoutElement> InteractiveMoveData<W> {
    fn raw_tile_render_location(&self, zoom: f64) -> Point<f64, Logical> {
        let scale = Scale::from(self.output.current_scale().fractional_scale());
        let window_size = self.tile.window_size();
        let pointer_offset_within_window = Point::from((
            window_size.w * self.pointer_ratio_within_window.0,
            window_size.h * self.pointer_ratio_within_window.1,
        ));
        let pos = self.pointer_pos_within_output
            - (pointer_offset_within_window + self.tile.window_loc()).upscale(zoom);
        // Round to physical pixels.
        pos.to_physical_precise_round(scale).to_logical(scale)
    }

    fn visual_tile_render_location(&self, zoom: f64) -> Point<f64, Logical> {
        let raw = self.raw_tile_render_location(zoom);
        if self.is_floating {
            return raw;
        }

        let scale = Scale::from(self.output.current_scale().fractional_scale());
        (raw + self.tile.render_offset().upscale(zoom))
            .to_physical_precise_round(scale)
            .to_logical(scale)
    }

    fn tile_render_location(&self, zoom: f64) -> Point<f64, Logical> {
        self.floating_hint.as_ref().map_or_else(
            || self.visual_tile_render_location(zoom),
            |hint| hint.snapped_tile_render_loc,
        )
    }
}

impl Default for FloatingMoveHint {
    fn default() -> Self {
        Self {
            buffers: Default::default(),
            rects: [Rectangle::default(); 6],
            snapped_tile_render_loc: Point::default(),
        }
    }
}

impl FloatingMoveHint {
    fn update(&mut self, geometry: FloatingMoveHintGeometry) {
        let outline_width = FLOATING_MOVE_HINT_OUTLINE_WIDTH;
        let rect = geometry.target_rect;

        self.rects[0] = Rectangle::new(rect.loc, Size::from((rect.size.w, outline_width)));
        self.rects[1] = Rectangle::new(
            Point::from((rect.loc.x, rect.loc.y + rect.size.h - outline_width)),
            Size::from((rect.size.w, outline_width)),
        );
        self.rects[2] = Rectangle::new(rect.loc, Size::from((outline_width, rect.size.h)));
        self.rects[3] = Rectangle::new(
            Point::from((rect.loc.x + rect.size.w - outline_width, rect.loc.y)),
            Size::from((outline_width, rect.size.h)),
        );

        let marker_half = FLOATING_MOVE_HINT_CENTER_MARKER_LENGTH / 2.;
        let marker_width = FLOATING_MOVE_HINT_CENTER_MARKER_WIDTH;
        let marker_origin = geometry.center - Point::from((marker_half, marker_width / 2.));
        self.rects[4] = Rectangle::new(marker_origin, Size::from((marker_half * 2., marker_width)));
        self.rects[5] = Rectangle::new(
            geometry.center - Point::from((marker_width / 2., marker_half)),
            Size::from((marker_width, marker_half * 2.)),
        );

        for (idx, (buffer, rect)) in self.buffers.iter_mut().zip(self.rects).enumerate() {
            let color = if idx < 4 {
                FLOATING_MOVE_HINT_OUTLINE_COLOR
            } else {
                FLOATING_MOVE_HINT_CENTER_COLOR
            };
            buffer.update(rect.size, color);
        }

        self.snapped_tile_render_loc = geometry.snapped_tile_render_loc;
    }

    fn render<R: NiriRenderer>(&self, push: &mut dyn FnMut(InteractiveMoveRenderElement<R>)) {
        for (buffer, rect) in self.buffers.iter().zip(self.rects) {
            let elem =
                SolidColorRenderElement::from_buffer(buffer, rect.loc, 1., Kind::Unspecified);
            push(elem.into());
        }
    }
}

impl ActivateWindow {
    pub fn map_smart(self, f: impl FnOnce() -> bool) -> bool {
        match self {
            ActivateWindow::Yes => true,
            ActivateWindow::Smart => f(),
            ActivateWindow::No => false,
        }
    }
}

impl HitType {
    pub fn offset_win_pos(mut self, offset: Point<f64, Logical>) -> Self {
        match &mut self {
            HitType::Input { win_pos } => *win_pos += offset,
            HitType::Activate { .. } => (),
        }
        self
    }

    pub fn hit_tile<W: LayoutElement>(
        tile: &Tile<W>,
        tile_pos: Point<f64, Logical>,
        point: Point<f64, Logical>,
    ) -> Option<(&W, Self)> {
        let pos_within_tile = point - tile_pos;
        tile.hit(pos_within_tile)
            .map(|hit| (tile.window(), hit.offset_win_pos(tile_pos)))
    }

    pub fn to_activate(self) -> Self {
        match self {
            HitType::Input { .. } => HitType::Activate {
                is_tab_indicator: false,
            },
            HitType::Activate { .. } => self,
        }
    }
}

impl Options {
    fn from_config(config: &Config) -> Self {
        Self {
            layout: config.layout.clone(),
            animations: config.animations.clone(),
            gestures: config.gestures,
            overview: config.overview,
            blur: config.blur,
            zoom: config.zoom,
            disable_resize_throttling: config.debug.disable_resize_throttling,
            disable_transactions: config.debug.disable_transactions,
            deactivate_unfocused_windows: config.debug.deactivate_unfocused_windows,
        }
    }

    fn with_merged_layout(mut self, part: Option<&niri_config::LayoutPart>) -> Self {
        if let Some(part) = part {
            self.layout.merge_with(part);
        }
        self
    }

    fn adjusted_for_scale(mut self, scale: f64) -> Self {
        self.layout.gaps = round_logical_in_physical_max1(scale, self.layout.gaps);
        self
    }
}

impl OverviewProgress {
    fn value(&self) -> f64 {
        match self {
            OverviewProgress::Animation(anim) => anim.value(),
            OverviewProgress::Gesture(gesture) => gesture.value,
            OverviewProgress::Open => 1.,
        }
    }

    fn is_animation(&self) -> bool {
        matches!(self, OverviewProgress::Animation(_))
    }
}

/// Animation for zoom level changes.
#[derive(Debug, Clone)]
pub struct ZoomLevelAnimation {
    anim: Animation,
    target: f64,
    cursor_pos: Option<Point<f64, Logical>>,
    output_size: Option<Size<f64, Logical>>,
    movement_mode: Option<ZoomMovementMode>,
    on_edge_cursor_anchor: Option<(f64, f64)>,
}

impl ZoomLevelAnimation {
    pub fn new(clock: Clock, from: f64, to: f64, config: niri_config::Animation) -> Self {
        Self {
            anim: Animation::new(clock, from, to, 0.0, config),
            target: to,
            cursor_pos: None,
            output_size: None,
            movement_mode: None,
            on_edge_cursor_anchor: None,
        }
    }

    pub fn with_cursor_tracking(
        mut self,
        cursor_pos: Option<Point<f64, Logical>>,
        output_size: Option<Size<f64, Logical>>,
        movement_mode: Option<ZoomMovementMode>,
        on_edge_cursor_anchor: Option<(f64, f64)>,
    ) -> Self {
        self.on_edge_cursor_anchor = on_edge_cursor_anchor;
        self.cursor_pos = cursor_pos;
        self.output_size = output_size;
        self.movement_mode = movement_mode;
        self
    }

    pub fn set_cursor_pos(&mut self, cursor_pos: Point<f64, Logical>) {
        self.cursor_pos = Some(cursor_pos);
    }

    pub fn compute_focal_or(
        &self,
        level: f64,
        fallback: Point<f64, Logical>,
    ) -> Point<f64, Logical> {
        let (Some(cursor), Some(size), Some(mode)) = (
            self.cursor_pos,
            self.output_size,
            self.movement_mode.as_ref(),
        ) else {
            return fallback;
        };

        if matches!(mode, ZoomMovementMode::OnEdge) {
            if let Some(anchor) = self.on_edge_cursor_anchor {
                return compute_focal_for_on_edge_anchor(cursor, level, size, anchor);
            }
        }

        compute_focal_for_cursor(cursor, level, size, mode)
    }

    pub fn value(&self) -> f64 {
        if self.anim.is_done() {
            self.target
        } else {
            self.anim.value()
        }
    }

    pub fn is_done(&self) -> bool {
        self.anim.is_done()
    }
}

/// Gesture tracking for zoom level changes.
#[derive(Debug, Clone)]
pub struct ZoomLevelGesture {
    pub tracker: SwipeTracker,
    pub start_level: f64,
    pub current_level: f64,
    pub current_focal: Point<f64, Logical>,
    /// Last log-scale value for computing log-space deltas from Wayland pinch events.
    /// Wayland provides absolute scale since gesture begin; we convert to log-space deltas.
    /// `None` means the first update hasn't been received yet.
    pub last_log_scale: Option<f64>,
    pub cursor_pos: Option<Point<f64, Logical>>,
    pub output_size: Option<Size<f64, Logical>>,
    pub movement_mode: Option<ZoomMovementMode>,
    pub on_edge_cursor_anchor: Option<(f64, f64)>,
}

impl ZoomLevelGesture {
    pub fn compute_focal_or(
        &self,
        level: f64,
        fallback: Point<f64, Logical>,
    ) -> Point<f64, Logical> {
        let (Some(cursor), Some(size), Some(mode)) = (
            self.cursor_pos,
            self.output_size,
            self.movement_mode.as_ref(),
        ) else {
            return fallback;
        };

        if matches!(mode, ZoomMovementMode::OnEdge) {
            if let Some(anchor) = self.on_edge_cursor_anchor {
                return compute_focal_for_on_edge_anchor(cursor, level, size, anchor);
            }
        }

        compute_focal_for_cursor(cursor, level, size, mode)
    }

    pub fn should_use_dynamic_tracking(
        movement_mode: Option<&ZoomMovementMode>,
        locked: bool,
        target_level: f64,
        level_changed: bool,
        cursor_available: bool,
        output_size_available: bool,
    ) -> bool {
        level_changed
            && !locked
            && target_level > 1.0
            && cursor_available
            && output_size_available
            && matches!(
                movement_mode,
                Some(ZoomMovementMode::Centered | ZoomMovementMode::OnEdge)
            )
    }

    pub fn compute_tracking_anchor(
        movement_mode: Option<&ZoomMovementMode>,
        cursor_local: Point<f64, Logical>,
        output_size: Size<f64, Logical>,
        current_level: f64,
        current_focal: Point<f64, Logical>,
    ) -> Option<(f64, f64)> {
        if matches!(movement_mode, Some(ZoomMovementMode::OnEdge)) {
            Some(compute_on_edge_cursor_anchor(
                cursor_local,
                current_level,
                current_focal,
                output_size,
            ))
        } else {
            None
        }
    }
}

/// Progress of zoom level changes - either animating or in a gesture.
#[derive(Debug, Clone)]
pub enum ZoomLevelProgress {
    Animation(ZoomLevelAnimation),
    Gesture(ZoomLevelGesture),
}

impl ZoomLevelProgress {
    pub fn level(&self) -> f64 {
        match self {
            ZoomLevelProgress::Animation(anim) => anim.value(),
            ZoomLevelProgress::Gesture(gesture) => gesture.current_level,
        }
    }

    pub fn focal_point(
        &self,
        current_level: f64,
        current_focal: Point<f64, Logical>,
    ) -> Point<f64, Logical> {
        match self {
            ZoomLevelProgress::Animation(anim) => {
                anim.compute_focal_or(current_level, current_focal)
            }
            ZoomLevelProgress::Gesture(gesture) => gesture.current_focal,
        }
    }

    pub fn is_animation(&self) -> bool {
        matches!(self, ZoomLevelProgress::Animation(_))
    }

    pub fn is_gesture(&self) -> bool {
        matches!(self, ZoomLevelProgress::Gesture(_))
    }

    pub fn is_done(&self) -> bool {
        match self {
            ZoomLevelProgress::Animation(anim) => anim.is_done(),
            ZoomLevelProgress::Gesture(_) => false,
        }
    }
}

/// Animation for focal point panning.
/// Uses separate X and Y animations to handle Point interpolation.
#[derive(Debug, Clone)]
pub struct ZoomFocalAnimation {
    pub x_anim: Animation,
    pub y_anim: Animation,
    pub target: Point<f64, Logical>,
    pub start: Point<f64, Logical>,
}

impl ZoomFocalAnimation {
    pub fn new(
        clock: Clock,
        from: Point<f64, Logical>,
        to: Point<f64, Logical>,
        config: niri_config::Animation,
    ) -> Self {
        Self {
            x_anim: Animation::new(clock.clone(), from.x, to.x, 0.0, config),
            y_anim: Animation::new(clock, from.y, to.y, 0.0, config),
            target: to,
            start: from,
        }
    }

    /// Get the current focal point value.
    /// When both animations are done, returns the target.
    pub fn value(&self) -> Point<f64, Logical> {
        if self.is_done() {
            self.target
        } else {
            Point::from((self.x_anim.value(), self.y_anim.value()))
        }
    }

    pub fn is_done(&self) -> bool {
        self.x_anim.is_done() && self.y_anim.is_done()
    }
}

#[derive(Debug, Clone, Default)]
pub struct ZoomTransition {
    level_progress: Option<ZoomLevelProgress>,
    focal_anim: Option<ZoomFocalAnimation>,
}

impl ZoomTransition {
    pub fn current_level(&self, fallback: f64) -> f64 {
        self.level_progress.as_ref().map_or(fallback, |p| p.level())
    }

    pub fn current_focal(
        &self,
        current_level: f64,
        fallback: Point<f64, Logical>,
    ) -> Point<f64, Logical> {
        if let Some(anim) = self.focal_anim.as_ref() {
            anim.value()
        } else if let Some(progress) = self.level_progress.as_ref() {
            progress.focal_point(current_level, fallback)
        } else {
            fallback
        }
    }

    pub fn level_is_animation(&self) -> bool {
        self.level_progress
            .as_ref()
            .is_some_and(|progress| progress.is_animation())
    }

    pub fn is_animation_ongoing(&self) -> bool {
        self.level_is_animation() || self.focal_anim.is_some()
    }

    pub fn set_level_animation(&mut self, anim: ZoomLevelAnimation) {
        self.level_progress = Some(ZoomLevelProgress::Animation(anim));
    }

    pub fn set_level_gesture(&mut self, gesture: ZoomLevelGesture) {
        self.level_progress = Some(ZoomLevelProgress::Gesture(gesture));
    }

    pub fn begin_gesture(&mut self, gesture: ZoomLevelGesture) {
        self.set_level_gesture(gesture);
    }

    pub fn take_level_gesture(&mut self) -> Option<ZoomLevelGesture> {
        match self.level_progress.take() {
            Some(ZoomLevelProgress::Gesture(gesture)) => Some(gesture),
            Some(other) => {
                self.level_progress = Some(other);
                None
            }
            None => None,
        }
    }

    pub fn level_gesture_mut(&mut self) -> Option<&mut ZoomLevelGesture> {
        match self.level_progress.as_mut() {
            Some(ZoomLevelProgress::Gesture(gesture)) => Some(gesture),
            _ => None,
        }
    }

    pub fn gesture_mut(&mut self) -> Option<&mut ZoomLevelGesture> {
        self.level_gesture_mut()
    }

    pub fn set_focal_animation(&mut self, focal_anim: Option<ZoomFocalAnimation>) {
        self.focal_anim = focal_anim;
    }

    pub fn clear_focal_animation(&mut self) {
        self.focal_anim = None;
    }

    pub fn set_cursor_pos(&mut self, pos: Point<f64, Logical>) {
        if let Some(progress) = &mut self.level_progress {
            match progress {
                ZoomLevelProgress::Gesture(gesture) => {
                    gesture.cursor_pos = Some(pos);
                    gesture.current_focal =
                        gesture.compute_focal_or(gesture.current_level, gesture.current_focal);
                }
                ZoomLevelProgress::Animation(anim) => anim.set_cursor_pos(pos),
            }
        }
    }

    pub fn mark_transitioning(&self, zoom_state: &mut OutputZoomState) {
        zoom_state.transitioning = self.transitioning();
    }

    pub fn begin_transition_from_state(
        &self,
        zoom_state: &mut OutputZoomState,
        level: f64,
        focal: Point<f64, Logical>,
    ) {
        zoom_state.level = level;
        zoom_state.focal = focal;
        self.mark_transitioning(zoom_state);
    }

    pub fn cancel_gesture_to_animation(
        &mut self,
        level_anim: ZoomLevelAnimation,
        clear_focal_animation: bool,
    ) {
        self.set_level_animation(level_anim);
        if clear_focal_animation {
            self.clear_focal_animation();
        }
    }

    pub fn finalize_gesture_to_animation(
        &mut self,
        level_anim: Option<ZoomLevelAnimation>,
        focal_anim: Option<ZoomFocalAnimation>,
        clear_focal_animation: bool,
    ) {
        if let Some(level_anim) = level_anim {
            self.set_level_animation(level_anim);
        }

        if let Some(focal_anim) = focal_anim {
            self.set_focal_animation(Some(focal_anim));
        } else if clear_focal_animation {
            self.clear_focal_animation();
        }
    }

    pub fn apply_to_state(&self, zoom_state: &mut OutputZoomState) {
        if let Some(progress) = self.level_progress.as_ref() {
            let current_level = progress.level();
            zoom_state.level = current_level;
            if self.focal_anim.is_none() {
                zoom_state.focal = progress.focal_point(current_level, zoom_state.focal);
            }
        }

        if let Some(anim) = self.focal_anim.as_ref() {
            zoom_state.focal = anim.value();
        }

        self.mark_transitioning(zoom_state);
    }

    pub fn transitioning(&self) -> bool {
        !self.is_done()
    }

    pub fn is_done(&self) -> bool {
        let level_done = self
            .level_progress
            .as_ref()
            .is_none_or(|progress| progress.is_done());
        let focal_done = self.focal_anim.as_ref().is_none_or(|anim| anim.is_done());

        level_done && focal_done
    }

    pub fn clear_if_done(&mut self) {
        if self.is_done() {
            self.level_progress = None;
            self.focal_anim = None;
        }
    }
}
impl RenderLayer {
    /// Returns `true` if the render layer is [`Normal`].
    ///
    /// [`Normal`]: RenderLayer::Normal
    #[must_use]
    pub fn is_normal(&self) -> bool {
        matches!(self, Self::Normal)
    }
}

impl<W: LayoutElement> Layout<W> {
    pub fn new(clock: Clock, config: &Config) -> Self {
        Self::with_options_and_workspaces(clock, config, Options::from_config(config))
    }

    pub fn with_options(clock: Clock, options: Options) -> Self {
        Self {
            monitor_set: MonitorSet::NoOutputs { workspaces: vec![] },
            is_active: true,
            last_active_workspace_id: HashMap::new(),
            sticky_without_outputs: Vec::new(),
            interactive_move: None,
            dnd: None,
            clock,
            update_render_elements_time: Duration::ZERO,
            overview_open: false,
            overview_progress: None,
            options: Rc::new(options),
            applying_linked_mirror_sync: false,
        }
    }

    pub fn clock(&self) -> &Clock {
        &self.clock
    }

    fn with_options_and_workspaces(clock: Clock, config: &Config, options: Options) -> Self {
        let opts = Rc::new(options);

        let workspaces = config
            .workspaces
            .iter()
            .map(|ws| {
                Workspace::new_with_config_no_outputs(Some(ws.clone()), clock.clone(), opts.clone())
            })
            .collect();

        Self {
            monitor_set: MonitorSet::NoOutputs { workspaces },
            is_active: true,
            last_active_workspace_id: HashMap::new(),
            sticky_without_outputs: Vec::new(),
            interactive_move: None,
            dnd: None,
            clock,
            update_render_elements_time: Duration::ZERO,
            overview_open: false,
            overview_progress: None,
            options: opts,
            applying_linked_mirror_sync: false,
        }
    }

    pub fn add_output(&mut self, output: Output, layout_config: Option<LayoutPart>) {
        self.monitor_set = match mem::take(&mut self.monitor_set) {
            MonitorSet::Normal {
                mut monitors,
                primary_idx,
                active_monitor_idx,
            } => {
                let new_output_idx = monitors.len();
                let mut workspaces = vec![];
                for source_idx in 0..monitors.len() {
                    let mut stopped_ws_switch = false;

                    for i in (0..monitors[source_idx].workspaces.len()).rev() {
                        let preferred = monitors[source_idx].workspaces[i].find_preferred_output(
                            monitors
                                .iter()
                                .map(|monitor| &monitor.output)
                                .chain(std::iter::once(&output)),
                        ) == Some(new_output_idx);
                        if !preferred {
                            continue;
                        }

                        let source = &mut monitors[source_idx];
                        let ws = source.workspaces.remove(i);

                        // FIXME: this can be coded in a way that the workspace switch won't be
                        // affected if the removed workspace is invisible. But this is good enough
                        // for now.
                        if source.workspace_switch.is_some() {
                            source.workspace_switch = None;
                            stopped_ws_switch = true;
                        }

                        // The user could've closed a window while remaining on this workspace, on
                        // another monitor. However, we will add an empty workspace in the end
                        // instead.
                        if ws.has_windows_or_name() {
                            workspaces.push(ws);
                        }

                        if i <= source.active_workspace_idx
                            // Generally when moving the currently active workspace, we want to
                            // fall back to the workspace above, so as not to end up on the last
                            // empty workspace. However, with empty workspace above first, when
                            // moving the workspace at index 1 (first non-empty), we want to stay
                            // at index 1, so as once again not to end up on an empty workspace.
                            //
                            // This comes into play at compositor startup when having named
                            // workspaces set up across multiple monitors. Without this check, the
                            // first monitor to connect can end up with the first empty workspace
                            // focused instead of the first named workspace.
                            && !(source.options.layout.empty_workspace_above_first
                                && source.active_workspace_idx == 1)
                        {
                            source.active_workspace_idx =
                                source.active_workspace_idx.saturating_sub(1);
                        }
                    }

                    let source = &mut monitors[source_idx];

                    // If we stopped a workspace switch, then we might need to clean up workspaces.
                    // Also if empty_workspace_above_first is set and there are only 2 workspaces
                    // left, both will be empty and one of them needs to be removed.
                    // clean_up_workspaces takes care of this.
                    if stopped_ws_switch
                        || (source.options.layout.empty_workspace_above_first
                            && source.workspaces.len() == 2)
                    {
                        source.clean_up_workspaces();
                    }
                }
                workspaces.reverse();

                let ws_id_to_activate = self.last_active_workspace_id.remove(&output.name());

                let mut monitor = Monitor::new(
                    output,
                    workspaces,
                    ws_id_to_activate,
                    self.clock.clone(),
                    self.options.clone(),
                    layout_config,
                );
                monitor.overview_open = self.overview_open;
                monitor.set_overview_progress(self.overview_progress.as_ref());
                monitors.push(monitor);

                MonitorSet::Normal {
                    monitors,
                    primary_idx,
                    active_monitor_idx,
                }
            }
            MonitorSet::NoOutputs { workspaces } => {
                let ws_id_to_activate = self.last_active_workspace_id.remove(&output.name());

                let mut monitor = Monitor::new(
                    output,
                    workspaces,
                    ws_id_to_activate,
                    self.clock.clone(),
                    self.options.clone(),
                    layout_config,
                );
                monitor.overview_open = self.overview_open;
                monitor.set_overview_progress(self.overview_progress.as_ref());

                // Make windows that were sticky before the last output was removed sticky again.
                let sticky_ids = mem::take(&mut self.sticky_without_outputs);
                if !sticky_ids.is_empty() {
                    for id in &sticky_ids {
                        let Some(ws) = monitor.workspaces.iter_mut().find(|ws| ws.has_window(id))
                        else {
                            continue;
                        };
                        let removed = ws.remove_tile(id, Transaction::new());
                        monitor.add_sticky_tile(removed.tile, false);
                    }
                    monitor.clean_up_workspaces();
                }

                MonitorSet::Normal {
                    monitors: vec![monitor],
                    primary_idx: 0,
                    active_monitor_idx: 0,
                }
            }
        }
    }

    pub fn remove_output(&mut self, output: &Output) {
        self.monitor_set = match mem::take(&mut self.monitor_set) {
            MonitorSet::Normal {
                mut monitors,
                mut primary_idx,
                mut active_monitor_idx,
            } => {
                let idx = monitors
                    .iter()
                    .position(|mon| &mon.output == output)
                    .expect("trying to remove non-existing output");
                let monitor = monitors.remove(idx);

                self.last_active_workspace_id.insert(
                    monitor.output_name().clone(),
                    monitor.workspaces[monitor.active_workspace_idx].id(),
                );

                let (mut workspaces, sticky_tiles) = monitor.into_workspaces_and_sticky();

                if monitors.is_empty() {
                    // Removed the last monitor.

                    for ws in &mut workspaces {
                        // Reset base options to layout ones.
                        ws.update_config(self.options.clone());
                    }

                    // Sticky tiles need a workspace to live on.
                    if workspaces.is_empty() && !sticky_tiles.is_empty() {
                        workspaces.push(Workspace::new_no_outputs(
                            self.clock.clone(),
                            self.options.clone(),
                        ));
                    }

                    if !sticky_tiles.is_empty() {
                        self.sticky_without_outputs = sticky_tiles
                            .iter()
                            .map(|tile| tile.window().id().clone())
                            .collect();

                        let ws = &mut workspaces[0];
                        for tile in sticky_tiles {
                            let width = ColumnWidth::Fixed(tile.tile_expected_or_current_size().w);
                            ws.add_tile(
                                tile,
                                WorkspaceAddWindowTarget::Auto,
                                ActivateWindow::No,
                                width,
                                false,
                                true,
                                None,
                            );
                        }
                    }

                    MonitorSet::NoOutputs { workspaces }
                } else {
                    if primary_idx >= idx {
                        // Update primary_idx to either still point at the same monitor, or at some
                        // other monitor if the primary has been removed.
                        primary_idx = primary_idx.saturating_sub(1);
                    }
                    if active_monitor_idx >= idx {
                        // Update active_monitor_idx to either still point at the same monitor, or
                        // at some other monitor if the active monitor has
                        // been removed.
                        active_monitor_idx = active_monitor_idx.saturating_sub(1);
                    }

                    for target_idx in 0..monitors.len() {
                        let target_workspaces = workspaces
                            .extract_if(.., |ws| {
                                ws.find_preferred_output(
                                    monitors.iter().map(|monitor| &monitor.output),
                                )
                                .unwrap_or(primary_idx)
                                    == target_idx
                            })
                            .collect();
                        monitors[target_idx].append_workspaces(target_workspaces);
                    }

                    let primary = &mut monitors[primary_idx];
                    for tile in sticky_tiles {
                        primary.add_sticky_tile(tile, false);
                    }

                    MonitorSet::Normal {
                        monitors,
                        primary_idx,
                        active_monitor_idx,
                    }
                }
            }
            MonitorSet::NoOutputs { .. } => {
                panic!("tried to remove output when there were already none")
            }
        }
    }

    pub fn add_column_by_idx(
        &mut self,
        monitor_idx: usize,
        workspace_idx: usize,
        column: Column<W>,
        activate: bool,
    ) {
        let MonitorSet::Normal {
            monitors,
            active_monitor_idx,
            ..
        } = &mut self.monitor_set
        else {
            panic!()
        };

        monitors[monitor_idx].add_column(workspace_idx, column, activate, None);

        if activate {
            *active_monitor_idx = monitor_idx;
        }
    }

    /// Adds a new window to the layout.
    ///
    /// Returns an output that the window was added to, if there were any outputs.
    pub fn add_window(
        &mut self,
        window: W,
        target: AddWindowTarget<W>,
        width: Option<PresetSize>,
        height: Option<PresetSize>,
        is_full_width: bool,
        is_floating: bool,
        is_sticky: bool,
        activate: ActivateWindow,
    ) -> Option<&Output> {
        let scrolling_height = height.map(SizeChange::from);
        let id = window.id().clone();

        match &mut self.monitor_set {
            MonitorSet::Normal {
                monitors,
                active_monitor_idx,
                ..
            } => {
                let (mon_idx, target) = match target {
                    AddWindowTarget::Auto => (*active_monitor_idx, MonitorAddWindowTarget::Auto),
                    AddWindowTarget::Output(output) => {
                        let mon_idx = monitors
                            .iter()
                            .position(|mon| mon.output == *output)
                            .unwrap();

                        (mon_idx, MonitorAddWindowTarget::Auto)
                    }
                    AddWindowTarget::Workspace(ws_id) => {
                        let mon_idx = monitors.iter().position(|mon| mon.has_ws(ws_id)).unwrap();

                        (
                            mon_idx,
                            MonitorAddWindowTarget::Workspace {
                                id: ws_id,
                                column_idx: None,
                            },
                        )
                    }
                    AddWindowTarget::NextTo(next_to) => {
                        if let Some(output) = self
                            .interactive_move
                            .as_ref()
                            .and_then(|move_| {
                                if let InteractiveMoveState::Moving(move_) = move_ {
                                    Some(move_)
                                } else {
                                    None
                                }
                            })
                            .filter(|move_| next_to == move_.tile.window().id())
                            .map(|move_| move_.output.clone())
                        {
                            // The next_to window is being interactively moved.
                            let mon_idx = monitors
                                .iter()
                                .position(|mon| mon.output == output)
                                .unwrap_or(*active_monitor_idx);

                            (mon_idx, MonitorAddWindowTarget::Auto)
                        } else {
                            if let Some(mon_idx) = monitors
                                .iter()
                                .position(|mon| mon.sticky_has_window(next_to))
                            {
                                (mon_idx, MonitorAddWindowTarget::Auto)
                            } else {
                                let mon_idx = monitors
                                    .iter()
                                    .position(|mon| {
                                        mon.workspaces.iter().any(|ws| ws.has_window(next_to))
                                    })
                                    .unwrap();
                                (mon_idx, MonitorAddWindowTarget::NextTo(next_to))
                            }
                        }
                    }
                };
                let mon = &mut monitors[mon_idx];

                let (ws_idx, _) = mon.resolve_add_window_target(target);
                let ws = &mon.workspaces[ws_idx];
                let scrolling_width = ws.resolve_scrolling_width(&window, width);

                mon.add_window(
                    window,
                    target,
                    activate,
                    scrolling_width,
                    is_full_width,
                    is_floating,
                    is_sticky,
                );

                if activate.map_smart(|| false) {
                    *active_monitor_idx = mon_idx;
                }

                // Set the default height for scrolling windows.
                if !is_floating {
                    if let Some(change) = scrolling_height {
                        let ws = mon
                            .workspaces
                            .iter_mut()
                            .find(|ws| ws.has_window(&id))
                            .unwrap();
                        ws.set_window_height(Some(&id), change);
                    }
                }

                Some(&mon.output)
            }
            MonitorSet::NoOutputs { workspaces } => {
                let (ws_idx, target) = match target {
                    AddWindowTarget::Auto => {
                        if workspaces.is_empty() {
                            workspaces.push(Workspace::new_no_outputs(
                                self.clock.clone(),
                                self.options.clone(),
                            ));
                        }

                        (0, WorkspaceAddWindowTarget::Auto)
                    }
                    AddWindowTarget::Output(_) => panic!(),
                    AddWindowTarget::Workspace(ws_id) => {
                        let ws_idx = workspaces.iter().position(|ws| ws.id() == ws_id).unwrap();
                        (ws_idx, WorkspaceAddWindowTarget::Auto)
                    }
                    AddWindowTarget::NextTo(next_to) => {
                        if self
                            .interactive_move
                            .as_ref()
                            .and_then(|move_| {
                                if let InteractiveMoveState::Moving(move_) = move_ {
                                    Some(move_)
                                } else {
                                    None
                                }
                            })
                            .filter(|move_| next_to == move_.tile.window().id())
                            .is_some()
                        {
                            // The next_to window is being interactively moved. If there are no
                            // other windows, we may have no workspaces at all.
                            if workspaces.is_empty() {
                                workspaces.push(Workspace::new_no_outputs(
                                    self.clock.clone(),
                                    self.options.clone(),
                                ));
                            }

                            (0, WorkspaceAddWindowTarget::Auto)
                        } else {
                            let ws_idx = workspaces
                                .iter()
                                .position(|ws| ws.has_window(next_to))
                                .unwrap();
                            (ws_idx, WorkspaceAddWindowTarget::NextTo(next_to))
                        }
                    }
                };
                let ws = &mut workspaces[ws_idx];

                let scrolling_width = ws.resolve_scrolling_width(&window, width);

                let tile = ws.make_tile(window);
                ws.add_tile(
                    tile,
                    target,
                    activate,
                    scrolling_width,
                    is_full_width,
                    is_floating || is_sticky,
                    None,
                );

                // Set the default height for scrolling windows.
                if !is_floating {
                    if let Some(change) = scrolling_height {
                        ws.set_window_height(Some(&id), change);
                    }
                }

                None
            }
        }
    }

    pub fn add_window_mirror(
        &mut self,
        source: &W::Id,
        window: W,
        target: AddWindowTarget<W>,
        activate: ActivateWindow,
    ) {
        let snapshot = self.mirror_source_snapshot(source).unwrap();
        let id = window.id().clone();

        let border = self
            .options
            .layout
            .border
            .merged_with(&window.rules().border);
        let border_width = if border.off { 0. } else { border.width };

        self.add_window(
            window,
            target,
            snapshot.width_as_preset_size(border_width),
            None,
            snapshot.is_full_width,
            snapshot.is_floating,
            snapshot.is_sticky,
            activate,
        );

        // Carry the exact column width over, the preset above may be off by rounding.
        if let Some(width) = snapshot.width {
            self.set_window_column_width_state(&id, width, snapshot.is_full_width);
        }
        if let Some(height) = snapshot.height {
            self.set_window_height_state(&id, height);
        }

        if snapshot.is_windowed_fullscreen {
            self.with_windows_mut(|window, _| {
                if window.id() == &id {
                    window.request_windowed_fullscreen(true);
                }
            });
        } else {
            if snapshot.is_pending_maximized {
                self.set_maximized(&id, true);
            }
            if snapshot.is_pending_fullscreen {
                self.set_fullscreen(&id, true);
            }
        }

        self.with_tile_mut(&id, |tile| {
            tile.floating_window_size = snapshot.floating_window_size;
            tile.restore_to_floating = snapshot.restore_to_floating;
            tile.sticky_restore_info = snapshot.sticky_restore_info.clone();
        });
    }

    pub fn toggle_window_mirror_link(&mut self, window: &W::Id) -> bool {
        let Some((source_id, new_value)) = self.window_by_id(window).and_then(|mapped| {
            mapped.is_mirror().then(|| {
                (
                    mapped.mirror_source_id().cloned().unwrap(),
                    !mapped.is_mirror_linked(),
                )
            })
        }) else {
            return false;
        };

        let mut updated = false;
        self.with_windows_mut(|mapped, _| {
            if mapped.id() == window {
                mapped.set_mirror_linked(new_value);
                updated = true;
            }
        });

        if updated && new_value {
            self.sync_linked_mirrors_from_real(&source_id);
        }

        updated
    }

    pub fn remove_window(
        &mut self,
        window: &W::Id,
        transaction: Transaction,
    ) -> Option<RemovedTile<W>> {
        if let Some(state) = &self.interactive_move {
            match state {
                InteractiveMoveState::Starting { window_id, .. } => {
                    if window_id == window {
                        self.interactive_move_end(window);
                    }
                }
                InteractiveMoveState::Moving(move_) => {
                    if move_.tile.window().id() == window {
                        let Some(InteractiveMoveState::Moving(move_)) =
                            self.interactive_move.take()
                        else {
                            unreachable!()
                        };

                        for mon in self.monitors_mut() {
                            mon.dnd_scroll_gesture_end();
                        }

                        // Unlock the view on the workspaces.
                        for ws in self.workspaces_mut() {
                            ws.dnd_scroll_gesture_end();
                        }

                        return Some(RemovedTile {
                            tile: move_.tile,
                            width: move_.width,
                            height: move_.height,
                            is_full_width: move_.is_full_width,
                            is_floating: move_.is_floating,
                            is_sticky: move_.is_sticky,
                        });
                    }
                }
            }
        }

        match &mut self.monitor_set {
            MonitorSet::Normal { monitors, .. } => {
                for mon in monitors {
                    if let Some(removed) = mon.remove_sticky_tile(window) {
                        return Some(removed);
                    }

                    for (idx, ws) in mon.workspaces.iter_mut().enumerate() {
                        if ws.has_window(window) {
                            let removed = ws.remove_tile(window, transaction);

                            // Clean up empty workspaces that are not active and not last.
                            if !ws.has_windows_or_name()
                                && idx != mon.active_workspace_idx
                                && idx != mon.workspaces.len() - 1
                                && mon.workspace_switch.is_none()
                            {
                                mon.workspaces.remove(idx);

                                if idx < mon.active_workspace_idx {
                                    mon.active_workspace_idx -= 1;
                                }
                            }

                            // Special case handling when empty_workspace_above_first is set and all
                            // workspaces are empty.
                            if mon.options.layout.empty_workspace_above_first
                                && mon.workspaces.len() == 2
                                && mon.workspace_switch.is_none()
                            {
                                assert!(!mon.workspaces[0].has_windows_or_name());
                                assert!(!mon.workspaces[1].has_windows_or_name());
                                mon.workspaces.remove(1);
                                mon.active_workspace_idx = 0;
                            }
                            return Some(removed);
                        }
                    }
                }
            }
            MonitorSet::NoOutputs { workspaces, .. } => {
                for (idx, ws) in workspaces.iter_mut().enumerate() {
                    if ws.has_window(window) {
                        let removed = ws.remove_tile(window, transaction);

                        // Clean up empty workspaces.
                        if !ws.has_windows_or_name() {
                            workspaces.remove(idx);
                        }

                        return Some(removed);
                    }
                }
            }
        }

        None
    }

    pub fn descendants_added(&mut self, id: &W::Id) -> bool {
        for mon in self.monitors_mut() {
            if mon.sticky.descendants_added(id) {
                return true;
            }
        }

        for ws in self.workspaces_mut() {
            if ws.descendants_added(id) {
                return true;
            }
        }

        false
    }

    pub fn update_window(&mut self, window: &W::Id, serial: Option<Serial>) {
        let sync_root = (!self.applying_linked_mirror_sync)
            .then(|| self.linked_mirror_sync_root_for_window(window))
            .flatten();

        let mut refresh_hint = None;
        if let Some(InteractiveMoveState::Moving(move_)) = &mut self.interactive_move {
            if move_.tile.window().id() == window {
                // Do this before calling update_window() so it can get up-to-date info.
                if let Some(serial) = serial {
                    move_.tile.window_mut().on_commit(serial);
                }

                move_.tile.update_window();
                refresh_hint = Some(move_.output.clone());
            }
        }

        let mut updated = refresh_hint.is_some();

        if !updated {
            match &mut self.monitor_set {
                MonitorSet::Normal { monitors, .. } => {
                    'monitors: for mon in monitors {
                        if mon.sticky.has_window(window) {
                            mon.sticky.update_window(window, serial);
                            updated = true;
                            break;
                        }

                        for ws in &mut mon.workspaces {
                            if ws.has_window(window) {
                                ws.update_window(window, serial);
                                updated = true;
                                break 'monitors;
                            }
                        }
                    }
                }
                MonitorSet::NoOutputs { workspaces, .. } => {
                    for ws in workspaces {
                        if ws.has_window(window) {
                            ws.update_window(window, serial);
                            updated = true;
                            break;
                        }
                    }
                }
            }
        }

        if let Some(output) = refresh_hint.as_ref() {
            self.refresh_interactive_move_hint(Some(output));
        }

        if updated {
            if let Some(source) = sync_root {
                self.sync_linked_mirrors_from_real(&source);
            }
        }
    }

    pub fn find_workspace_by_id(&self, id: WorkspaceId) -> Option<(usize, &Workspace<W>)> {
        match &self.monitor_set {
            MonitorSet::Normal { ref monitors, .. } => {
                for mon in monitors {
                    if let Some(index) = mon.idx_of_ws(id) {
                        let workspace = &mon.workspaces[index];
                        return Some((index, workspace));
                    }
                }
            }
            MonitorSet::NoOutputs { workspaces } => {
                if let Some((index, workspace)) =
                    workspaces.iter().enumerate().find(|(_, w)| w.id() == id)
                {
                    return Some((index, workspace));
                }
            }
        }

        None
    }

    pub fn find_workspace_by_name(&self, workspace_name: &str) -> Option<(usize, &Workspace<W>)> {
        match &self.monitor_set {
            MonitorSet::Normal { ref monitors, .. } => {
                for mon in monitors {
                    if let Some((index, workspace)) =
                        mon.workspaces.iter().enumerate().find(|(_, w)| {
                            w.name
                                .as_ref()
                                .is_some_and(|name| name.eq_ignore_ascii_case(workspace_name))
                        })
                    {
                        return Some((index, workspace));
                    }
                }
            }
            MonitorSet::NoOutputs { workspaces } => {
                if let Some((index, workspace)) = workspaces.iter().enumerate().find(|(_, w)| {
                    w.name
                        .as_ref()
                        .is_some_and(|name| name.eq_ignore_ascii_case(workspace_name))
                }) {
                    return Some((index, workspace));
                }
            }
        }

        None
    }

    pub fn find_workspace_by_ref(
        &mut self,
        reference: WorkspaceReference,
    ) -> Option<&mut Workspace<W>> {
        if let WorkspaceReference::Index(index) = reference {
            self.active_monitor().and_then(|m| {
                let index = index.saturating_sub(1) as usize;
                m.workspaces.get_mut(index)
            })
        } else {
            self.workspaces_mut().find(|ws| match &reference {
                WorkspaceReference::Name(ref_name) => ws
                    .name
                    .as_ref()
                    .is_some_and(|name| name.eq_ignore_ascii_case(ref_name)),
                WorkspaceReference::Id(id) => ws.id().get() == *id,
                WorkspaceReference::Index(_) => unreachable!(),
            })
        }
    }

    pub fn unname_workspace(&mut self, workspace_name: &str) {
        self.unname_workspace_by_ref(WorkspaceReference::Name(workspace_name.into()));
    }

    pub fn unname_workspace_by_ref(&mut self, reference: WorkspaceReference) {
        let id = self.find_workspace_by_ref(reference).map(|ws| ws.id());
        if let Some(id) = id {
            self.unname_workspace_by_id(id);
        }
    }

    pub fn unname_workspace_by_id(&mut self, id: WorkspaceId) {
        match &mut self.monitor_set {
            MonitorSet::Normal { monitors, .. } => {
                for mon in monitors {
                    if mon.unname_workspace(id) {
                        return;
                    }
                }
            }
            MonitorSet::NoOutputs { workspaces } => {
                for (idx, ws) in workspaces.iter_mut().enumerate() {
                    if ws.id() == id {
                        ws.unname();

                        // Clean up empty workspaces.
                        if !ws.has_windows() {
                            workspaces.remove(idx);
                        }

                        return;
                    }
                }
            }
        }
    }

    pub fn find_window_and_output(&self, wl_surface: &WlSurface) -> Option<(&W, Option<&Output>)> {
        if let Some(InteractiveMoveState::Moving(move_)) = &self.interactive_move {
            if move_.tile.window().is_wl_surface(wl_surface) {
                return Some((move_.tile.window(), Some(&move_.output)));
            }
        }

        match &self.monitor_set {
            MonitorSet::Normal { monitors, .. } => {
                for mon in monitors {
                    if let Some(window) = mon
                        .sticky
                        .tiles()
                        .find(|tile| tile.window().is_wl_surface(wl_surface))
                        .map(Tile::window)
                    {
                        return Some((window, Some(&mon.output)));
                    }

                    for ws in &mon.workspaces {
                        if let Some(window) = ws.find_wl_surface(wl_surface) {
                            return Some((window, Some(&mon.output)));
                        }
                    }
                }
            }
            MonitorSet::NoOutputs { workspaces } => {
                for ws in workspaces {
                    if let Some(window) = ws.find_wl_surface(wl_surface) {
                        return Some((window, None));
                    }
                }
            }
        }

        None
    }

    pub fn find_window_and_output_mut(
        &mut self,
        wl_surface: &WlSurface,
    ) -> Option<(&mut W, Option<&Output>)> {
        if let Some(InteractiveMoveState::Moving(move_)) = &mut self.interactive_move {
            if move_.tile.window().is_wl_surface(wl_surface) {
                return Some((move_.tile.window_mut(), Some(&move_.output)));
            }
        }

        match &mut self.monitor_set {
            MonitorSet::Normal { monitors, .. } => {
                for mon in monitors {
                    if let Some(window) = mon
                        .sticky
                        .tiles_mut()
                        .find(|tile| tile.window().is_wl_surface(wl_surface))
                        .map(Tile::window_mut)
                    {
                        return Some((window, Some(&mon.output)));
                    }

                    for ws in &mut mon.workspaces {
                        if let Some(window) = ws.find_wl_surface_mut(wl_surface) {
                            return Some((window, Some(&mon.output)));
                        }
                    }
                }
            }
            MonitorSet::NoOutputs { workspaces } => {
                for ws in workspaces {
                    if let Some(window) = ws.find_wl_surface_mut(wl_surface) {
                        return Some((window, None));
                    }
                }
            }
        }

        None
    }

    /// Computes the window-geometry-relative target rect for popup unconstraining.
    ///
    /// We will try to fit popups inside this rect.
    ///
    /// If `overflow` is true, prefer to return the working area region even for the scrolling
    /// layout where popups are normally kept constrained to the column width. This is used for
    /// IME popups where this is a more expected behavior.
    pub fn popup_target_rect(&self, window: &W::Id, overflow: bool) -> Rectangle<f64, Logical> {
        if let Some(InteractiveMoveState::Moving(move_)) = &self.interactive_move {
            if move_.tile.window().id() == window {
                // Follow the scrolling layout logic.
                let output_size = output_size(&move_.output);
                let tile_pos = move_.tile_render_location(1.);

                let target = if overflow {
                    let mut target = Rectangle::from_size(output_size);
                    target.loc -= tile_pos;
                    target.loc -= move_.tile.window_loc();
                    target
                } else {
                    let width = move_.tile.window_size().w;
                    let height = output_size.h;
                    let mut target = Rectangle::from_size(Size::from((width, height)));
                    // FIXME: ideally this shouldn't include the tile render offset, but the code
                    // duplication would be a bit annoying for this edge case.
                    target.loc.y -= tile_pos.y;
                    target.loc.y -= move_.tile.window_loc().y;
                    target
                };

                return target;
            }
        }

        if let MonitorSet::Normal { monitors, .. } = &self.monitor_set {
            if let Some(mon) = monitors.iter().find(|mon| mon.sticky_has_window(window)) {
                if let Some(target) = mon.sticky.popup_target_rect(window) {
                    return target;
                }
            }
        }

        self.workspaces()
            .find_map(|(_, _, ws)| ws.popup_target_rect(window, overflow))
            .unwrap()
    }

    pub fn update_output_size(&mut self, output: &Output) {
        let _span = tracy_client::span!("Layout::update_output_size");

        if let Some(InteractiveMoveState::Moving(move_)) = &mut self.interactive_move {
            if move_.output == *output {
                let scale = move_.output.current_scale();
                move_
                    .tile
                    .window()
                    .set_preferred_scale_transform(scale, move_.output.current_transform());

                let view_size = output_size(&move_.output);
                let scale = scale.fractional_scale();
                let options = Options::clone(&self.options)
                    .with_merged_layout(move_.output_config.as_ref())
                    .with_merged_layout(move_.workspace_config.as_ref().map(|(_, c)| c))
                    .adjusted_for_scale(scale);
                move_.tile.update_config(view_size, scale, Rc::new(options));
            }
        }

        let Some(mon) = self.monitor_for_output_mut(output) else {
            error!("monitor missing in update_output_size()");
            return;
        };

        mon.update_output_size();

        // Keep the zoom focal point within the resized output.
        let size = mon.view_size();
        let focal = &mut mon.zoom_state.focal;
        focal.x = focal.x.clamp(0., (size.w - f64::EPSILON).max(0.));
        focal.y = focal.y.clamp(0., (size.h - f64::EPSILON).max(0.));
    }

    pub fn scroll_amount_to_activate(&self, window: &W::Id) -> f64 {
        if let Some(InteractiveMoveState::Moving(move_)) = &self.interactive_move {
            if move_.tile.window().id() == window {
                return 0.;
            }
        }

        for mon in self.monitors() {
            for ws in &mon.workspaces {
                if ws.has_window(window) {
                    return ws.scroll_amount_to_activate(window);
                }
            }
        }

        0.
    }

    pub fn should_trigger_focus_follows_mouse_on(&self, window: &W::Id) -> bool {
        // During an animation, it's easy to trigger focus-follows-mouse on the previous workspace,
        // especially when clicking to switch workspace on a bar of some kind. This cancels the
        // workspace switch, which is annoying and not intended.
        //
        // This function allows focus-follows-mouse to trigger only on the animation target
        // workspace.
        if let Some(InteractiveMoveState::Moving(move_)) = &self.interactive_move {
            if move_.tile.window().id() == window {
                return true;
            }
        }

        let MonitorSet::Normal { monitors, .. } = &self.monitor_set else {
            return true;
        };

        if self.is_sticky_window(window) {
            return true;
        }

        let (mon, ws_idx) = monitors
            .iter()
            .find_map(|mon| {
                mon.workspaces
                    .iter()
                    .position(|ws| ws.has_window(window))
                    .map(|ws_idx| (mon, ws_idx))
            })
            .unwrap();

        // During a gesture, focus-follows-mouse does not cause any unintended workspace switches.
        if let Some(WorkspaceSwitch::Gesture(_)) = mon.workspace_switch {
            return true;
        }

        ws_idx == mon.active_workspace_idx
    }

    pub fn activate_window(&mut self, window: &W::Id) {
        if let Some(InteractiveMoveState::Moving(move_)) = &self.interactive_move {
            if move_.tile.window().id() == window {
                return;
            }
        }

        let MonitorSet::Normal {
            monitors,
            active_monitor_idx,
            ..
        } = &mut self.monitor_set
        else {
            return;
        };

        for (monitor_idx, mon) in monitors.iter_mut().enumerate() {
            if mon.sticky_has_window(window) {
                if mon.activate_sticky_window(window) {
                    *active_monitor_idx = monitor_idx;
                }
                return;
            }
        }

        for (monitor_idx, mon) in monitors.iter_mut().enumerate() {
            for (workspace_idx, ws) in mon.workspaces.iter_mut().enumerate() {
                if ws.activate_window(window) {
                    *active_monitor_idx = monitor_idx;
                    mon.focus_workspace();

                    // If currently in the middle of a vertical swipe between the target workspace
                    // and some other, don't switch the workspace.
                    match &mon.workspace_switch {
                        Some(WorkspaceSwitch::Gesture(gesture))
                            if gesture.current_idx.floor() == workspace_idx as f64
                                || gesture.current_idx.ceil() == workspace_idx as f64 => {}
                        _ => mon.switch_workspace(workspace_idx, true),
                    }

                    return;
                }
            }
        }
    }

    pub fn activate_window_without_raising(&mut self, window: &W::Id) {
        if let Some(InteractiveMoveState::Moving(move_)) = &self.interactive_move {
            if move_.tile.window().id() == window {
                return;
            }
        }

        let MonitorSet::Normal {
            monitors,
            active_monitor_idx,
            ..
        } = &mut self.monitor_set
        else {
            return;
        };

        for (monitor_idx, mon) in monitors.iter_mut().enumerate() {
            if mon.sticky_has_window(window) {
                if mon.activate_sticky_window_without_raising(window) {
                    *active_monitor_idx = monitor_idx;
                }
                return;
            }
        }

        for (monitor_idx, mon) in monitors.iter_mut().enumerate() {
            for (workspace_idx, ws) in mon.workspaces.iter_mut().enumerate() {
                if ws.activate_window_without_raising(window) {
                    *active_monitor_idx = monitor_idx;
                    mon.focus_workspace();

                    // If currently in the middle of a vertical swipe between the target workspace
                    // and some other, don't switch the workspace.
                    match &mon.workspace_switch {
                        Some(WorkspaceSwitch::Gesture(gesture))
                            if gesture.current_idx.floor() == workspace_idx as f64
                                || gesture.current_idx.ceil() == workspace_idx as f64 => {}
                        _ => mon.switch_workspace(workspace_idx, true),
                    }

                    return;
                }
            }
        }
    }

    pub fn active_output(&self) -> Option<&Output> {
        let MonitorSet::Normal {
            monitors,
            active_monitor_idx,
            ..
        } = &self.monitor_set
        else {
            return None;
        };

        Some(&monitors[*active_monitor_idx].output)
    }

    pub fn active_workspace(&self) -> Option<&Workspace<W>> {
        let MonitorSet::Normal {
            monitors,
            active_monitor_idx,
            ..
        } = &self.monitor_set
        else {
            return None;
        };

        let mon = &monitors[*active_monitor_idx];
        Some(&mon.workspaces[mon.active_workspace_idx])
    }

    /// Like active_workspace_mut(), but doesn't move focus away from sticky windows.
    fn active_workspace_mut_keep_focus(&mut self) -> Option<&mut Workspace<W>> {
        let mon = self.active_monitor()?;
        Some(&mut mon.workspaces[mon.active_workspace_idx])
    }

    pub fn active_workspace_mut(&mut self) -> Option<&mut Workspace<W>> {
        let MonitorSet::Normal {
            monitors,
            active_monitor_idx,
            ..
        } = &mut self.monitor_set
        else {
            return None;
        };

        let mon = &mut monitors[*active_monitor_idx];
        mon.focus_workspace();
        Some(&mut mon.workspaces[mon.active_workspace_idx])
    }

    pub fn windows_for_output(&self, output: &Output) -> impl Iterator<Item = &W> + '_ {
        let MonitorSet::Normal { monitors, .. } = &self.monitor_set else {
            panic!()
        };

        let moving_window = self
            .interactive_move
            .as_ref()
            .and_then(|x| x.moving())
            .filter(|move_| move_.output == *output)
            .map(|move_| move_.tile.window())
            .into_iter();

        let mon = monitors.iter().find(|mon| &mon.output == output).unwrap();
        let sticky_windows = mon.sticky.tiles().map(Tile::window);
        let mon_windows = mon.workspaces.iter().flat_map(|ws| ws.windows());

        moving_window.chain(sticky_windows).chain(mon_windows)
    }

    pub fn windows_for_output_mut(&mut self, output: &Output) -> impl Iterator<Item = &mut W> + '_ {
        let MonitorSet::Normal { monitors, .. } = &mut self.monitor_set else {
            panic!()
        };

        let moving_window = self
            .interactive_move
            .as_mut()
            .and_then(|x| x.moving_mut())
            .filter(|move_| move_.output == *output)
            .map(|move_| move_.tile.window_mut())
            .into_iter();

        let mon = monitors
            .iter_mut()
            .find(|mon| &mon.output == output)
            .unwrap();
        let sticky_windows = mon.sticky.tiles_mut().map(Tile::window_mut);
        let mon_windows = mon.workspaces.iter_mut().flat_map(|ws| ws.windows_mut());

        moving_window.chain(sticky_windows).chain(mon_windows)
    }

    pub fn with_windows(
        &self,
        mut f: impl FnMut(&W, Option<&Output>, Option<WorkspaceId>, WindowLayout),
    ) {
        if let Some(InteractiveMoveState::Moving(move_)) = &self.interactive_move {
            // We don't fill any positions for interactively moved windows.
            let layout = move_.tile.ipc_layout_template();
            f(move_.tile.window(), Some(&move_.output), None, layout);
        }

        match &self.monitor_set {
            MonitorSet::Normal { monitors, .. } => {
                for mon in monitors {
                    for (tile, layout) in mon.sticky.tiles_with_ipc_layouts() {
                        f(tile.window(), Some(&mon.output), None, layout);
                    }
                    for ws in &mon.workspaces {
                        for (tile, layout) in ws.tiles_with_ipc_layouts() {
                            f(tile.window(), Some(&mon.output), Some(ws.id()), layout);
                        }
                    }
                }
            }
            MonitorSet::NoOutputs { workspaces } => {
                for ws in workspaces {
                    for (tile, layout) in ws.tiles_with_ipc_layouts() {
                        f(tile.window(), None, Some(ws.id()), layout);
                    }
                }
            }
        }
    }

    pub fn with_windows_mut(&mut self, mut f: impl FnMut(&mut W, Option<&Output>)) {
        if let Some(InteractiveMoveState::Moving(move_)) = &mut self.interactive_move {
            f(move_.tile.window_mut(), Some(&move_.output));
        }

        match &mut self.monitor_set {
            MonitorSet::Normal { monitors, .. } => {
                for mon in monitors {
                    for win in mon.sticky.tiles_mut().map(Tile::window_mut) {
                        f(win, Some(&mon.output));
                    }
                    for ws in &mut mon.workspaces {
                        for win in ws.windows_mut() {
                            f(win, Some(&mon.output));
                        }
                    }
                }
            }
            MonitorSet::NoOutputs { workspaces } => {
                for ws in workspaces {
                    for win in ws.windows_mut() {
                        f(win, None);
                    }
                }
            }
        }
    }

    fn active_monitor(&mut self) -> Option<&mut Monitor<W>> {
        let MonitorSet::Normal {
            monitors,
            active_monitor_idx,
            ..
        } = &mut self.monitor_set
        else {
            return None;
        };

        Some(&mut monitors[*active_monitor_idx])
    }

    pub fn active_monitor_ref(&self) -> Option<&Monitor<W>> {
        let MonitorSet::Normal {
            monitors,
            active_monitor_idx,
            ..
        } = &self.monitor_set
        else {
            return None;
        };

        Some(&monitors[*active_monitor_idx])
    }

    pub fn monitors(&self) -> impl Iterator<Item = &Monitor<W>> + '_ {
        let monitors = if let MonitorSet::Normal { monitors, .. } = &self.monitor_set {
            &monitors[..]
        } else {
            &[][..]
        };

        monitors.iter()
    }

    pub fn monitors_mut(&mut self) -> impl Iterator<Item = &mut Monitor<W>> + '_ {
        let monitors = if let MonitorSet::Normal { monitors, .. } = &mut self.monitor_set {
            &mut monitors[..]
        } else {
            &mut [][..]
        };

        monitors.iter_mut()
    }

    pub fn monitor_for_output(&self, output: &Output) -> Option<&Monitor<W>> {
        self.monitors().find(|mon| &mon.output == output)
    }

    pub fn monitor_for_output_mut(&mut self, output: &Output) -> Option<&mut Monitor<W>> {
        self.monitors_mut().find(|mon| &mon.output == output)
    }

    pub fn monitor_for_workspace(&self, workspace_name: &str) -> Option<&Monitor<W>> {
        self.monitors().find(|monitor| {
            monitor.workspaces.iter().any(|ws| {
                ws.name
                    .as_ref()
                    .is_some_and(|name| name.eq_ignore_ascii_case(workspace_name))
            })
        })
    }

    pub fn outputs(&self) -> impl Iterator<Item = &Output> + '_ {
        self.monitors().map(|mon| &mon.output)
    }

    pub fn move_left(&mut self, focus: bool) {
        let Some(workspace) = self.active_workspace_mut() else {
            return;
        };
        workspace.move_left(focus);
    }

    pub fn move_right(&mut self, focus: bool) {
        let Some(workspace) = self.active_workspace_mut() else {
            return;
        };
        workspace.move_right(focus);
    }

    pub fn move_column_to_first(&mut self, focus: bool) {
        let Some(workspace) = self.active_workspace_mut() else {
            return;
        };
        workspace.move_column_to_first(focus);
    }

    pub fn move_column_to_last(&mut self, focus: bool) {
        let Some(workspace) = self.active_workspace_mut() else {
            return;
        };
        workspace.move_column_to_last(focus);
    }

    pub fn move_column_left_or_to_output(&mut self, output: &Output) -> bool {
        if let Some(workspace) = self.active_workspace_mut() {
            if workspace.move_left(true) {
                return false;
            }
        }

        self.move_column_to_output(output, None, true);
        true
    }

    pub fn move_column_right_or_to_output(&mut self, output: &Output) -> bool {
        if let Some(workspace) = self.active_workspace_mut() {
            if workspace.move_right(true) {
                return false;
            }
        }

        self.move_column_to_output(output, None, true);
        true
    }

    pub fn move_column_to_index(&mut self, index: usize, focus: bool) {
        let Some(workspace) = self.active_workspace_mut() else {
            return;
        };
        workspace.move_column_to_index(index, focus);
    }

    pub fn move_down(&mut self, focus: bool) {
        let Some(workspace) = self.active_workspace_mut() else {
            return;
        };
        workspace.move_down(focus);
    }

    pub fn move_up(&mut self, focus: bool) {
        let Some(workspace) = self.active_workspace_mut() else {
            return;
        };
        workspace.move_up(focus);
    }

    pub fn move_down_or_to_workspace_down(&mut self) {
        let Some(monitor) = self.active_monitor() else {
            return;
        };
        monitor.move_down_or_to_workspace_down();
    }

    pub fn move_up_or_to_workspace_up(&mut self) {
        let Some(monitor) = self.active_monitor() else {
            return;
        };
        monitor.move_up_or_to_workspace_up();
    }

    pub fn consume_or_expel_window_left(&mut self, window: Option<&W::Id>) {
        if let Some(InteractiveMoveState::Moving(move_)) = &mut self.interactive_move {
            if window.is_none() || window == Some(move_.tile.window().id()) {
                return;
            }
        }

        if let Some(window) = window {
            if self.is_sticky_window(window) {
                return;
            }
        } else if self
            .active_monitor_ref()
            .is_some_and(|mon| mon.sticky_is_active())
        {
            return;
        }

        let workspace = if let Some(window) = window {
            self.workspace_for_window_mut(window)
        } else {
            self.active_workspace_mut()
        };

        let Some(workspace) = workspace else {
            return;
        };
        workspace.consume_or_expel_window_left(window);
    }

    pub fn consume_or_expel_window_right(&mut self, window: Option<&W::Id>) {
        if let Some(InteractiveMoveState::Moving(move_)) = &mut self.interactive_move {
            if window.is_none() || window == Some(move_.tile.window().id()) {
                return;
            }
        }

        if let Some(window) = window {
            if self.is_sticky_window(window) {
                return;
            }
        } else if self
            .active_monitor_ref()
            .is_some_and(|mon| mon.sticky_is_active())
        {
            return;
        }

        let workspace = if let Some(window) = window {
            self.workspace_for_window_mut(window)
        } else {
            self.active_workspace_mut()
        };

        let Some(workspace) = workspace else {
            return;
        };
        workspace.consume_or_expel_window_right(window);
    }

    pub fn focus_left(&mut self) {
        let Some(workspace) = self.active_workspace_mut() else {
            return;
        };
        workspace.focus_left();
    }

    pub fn focus_right(&mut self) {
        let Some(workspace) = self.active_workspace_mut() else {
            return;
        };
        workspace.focus_right();
    }

    pub fn focus_column_first(&mut self) {
        let Some(workspace) = self.active_workspace_mut() else {
            return;
        };
        workspace.focus_column_first();
    }

    pub fn focus_column_last(&mut self) {
        let Some(workspace) = self.active_workspace_mut() else {
            return;
        };
        workspace.focus_column_last();
    }

    pub fn focus_column_right_or_first(&mut self) {
        let Some(workspace) = self.active_workspace_mut() else {
            return;
        };
        workspace.focus_column_right_or_first();
    }

    pub fn focus_column_left_or_last(&mut self) {
        let Some(workspace) = self.active_workspace_mut() else {
            return;
        };
        workspace.focus_column_left_or_last();
    }

    pub fn focus_column(&mut self, index: usize) {
        let Some(workspace) = self.active_workspace_mut() else {
            return;
        };
        workspace.focus_column(index);
    }

    pub fn focus_window_up_or_output(&mut self, output: &Output) -> bool {
        if let Some(workspace) = self.active_workspace_mut() {
            if workspace.focus_up() {
                return false;
            }
        }

        self.focus_output(output);
        true
    }

    pub fn focus_window_down_or_output(&mut self, output: &Output) -> bool {
        if let Some(workspace) = self.active_workspace_mut() {
            if workspace.focus_down() {
                return false;
            }
        }

        self.focus_output(output);
        true
    }

    pub fn focus_column_left_or_output(&mut self, output: &Output) -> bool {
        if let Some(workspace) = self.active_workspace_mut() {
            if workspace.focus_left() {
                return false;
            }
        }

        self.focus_output(output);
        true
    }

    pub fn focus_column_right_or_output(&mut self, output: &Output) -> bool {
        if let Some(workspace) = self.active_workspace_mut() {
            if workspace.focus_right() {
                return false;
            }
        }

        self.focus_output(output);
        true
    }

    pub fn focus_window_in_column(&mut self, index: u8) {
        let Some(workspace) = self.active_workspace_mut() else {
            return;
        };
        workspace.focus_window_in_column(index);
    }

    pub fn focus_down(&mut self) {
        let Some(workspace) = self.active_workspace_mut() else {
            return;
        };
        workspace.focus_down();
    }

    pub fn focus_up(&mut self) {
        let Some(workspace) = self.active_workspace_mut() else {
            return;
        };
        workspace.focus_up();
    }

    pub fn focus_down_or_left(&mut self) {
        let Some(workspace) = self.active_workspace_mut() else {
            return;
        };
        workspace.focus_down_or_left();
    }

    pub fn focus_down_or_right(&mut self) {
        let Some(workspace) = self.active_workspace_mut() else {
            return;
        };
        workspace.focus_down_or_right();
    }

    pub fn focus_up_or_left(&mut self) {
        let Some(workspace) = self.active_workspace_mut() else {
            return;
        };
        workspace.focus_up_or_left();
    }

    pub fn focus_up_or_right(&mut self) {
        let Some(workspace) = self.active_workspace_mut() else {
            return;
        };
        workspace.focus_up_or_right();
    }

    pub fn focus_window_or_workspace_down(&mut self) {
        let Some(monitor) = self.active_monitor() else {
            return;
        };
        monitor.focus_window_or_workspace_down();
    }

    pub fn focus_window_or_workspace_up(&mut self) {
        let Some(monitor) = self.active_monitor() else {
            return;
        };
        monitor.focus_window_or_workspace_up();
    }

    pub fn focus_window_top(&mut self) {
        let Some(workspace) = self.active_workspace_mut() else {
            return;
        };
        workspace.focus_window_top();
    }

    pub fn focus_window_bottom(&mut self) {
        let Some(workspace) = self.active_workspace_mut() else {
            return;
        };
        workspace.focus_window_bottom();
    }

    pub fn focus_window_down_or_top(&mut self) {
        let Some(workspace) = self.active_workspace_mut() else {
            return;
        };
        workspace.focus_window_down_or_top();
    }

    pub fn focus_window_up_or_bottom(&mut self) {
        let Some(workspace) = self.active_workspace_mut() else {
            return;
        };
        workspace.focus_window_up_or_bottom();
    }

    pub fn move_to_workspace_up(&mut self, focus: bool) {
        if self
            .active_monitor_ref()
            .is_some_and(|mon| mon.sticky_is_active())
        {
            return;
        }

        let Some(monitor) = self.active_monitor() else {
            return;
        };
        let activate = if focus {
            ActivateWindow::Smart
        } else {
            ActivateWindow::No
        };
        monitor.move_to_workspace_up(activate);
    }

    pub fn move_to_workspace_down(&mut self, focus: bool) {
        if self
            .active_monitor_ref()
            .is_some_and(|mon| mon.sticky_is_active())
        {
            return;
        }

        let Some(monitor) = self.active_monitor() else {
            return;
        };
        let activate = if focus {
            ActivateWindow::Smart
        } else {
            ActivateWindow::No
        };
        monitor.move_to_workspace_down(activate);
    }

    pub fn move_to_workspace(
        &mut self,
        window: Option<&W::Id>,
        idx: usize,
        activate: ActivateWindow,
    ) {
        if let Some(InteractiveMoveState::Moving(move_)) = &mut self.interactive_move {
            if window.is_none() || window == Some(move_.tile.window().id()) {
                return;
            }
        }

        if let Some(window) = window {
            if self.is_sticky_window(window) {
                return;
            }
        } else if self
            .active_monitor_ref()
            .is_some_and(|mon| mon.sticky_is_active())
        {
            return;
        }

        let monitor = if let Some(window) = window {
            match &mut self.monitor_set {
                MonitorSet::Normal { monitors, .. } => monitors
                    .iter_mut()
                    .find(|mon| mon.has_window(window))
                    .unwrap(),
                MonitorSet::NoOutputs { .. } => {
                    return;
                }
            }
        } else {
            let Some(monitor) = self.active_monitor() else {
                return;
            };
            monitor
        };
        monitor.move_to_workspace(window, idx, activate);
    }

    /// Moves the focused window to a new workspace right below or above the reference workspace.
    ///
    /// Without a reference, uses the active workspace. A reference without an output means the
    /// active output.
    pub fn move_to_new_workspace(
        &mut self,
        reference: Option<(Option<Output>, usize)>,
        below: bool,
        focus: bool,
    ) {
        let Some((output, idx)) = self.add_workspace_for_move(reference, below) else {
            return;
        };

        let activate = if focus {
            ActivateWindow::Smart
        } else {
            ActivateWindow::No
        };

        if let Some(output) = output {
            self.move_to_output(None, &output, Some(idx), activate);
        } else {
            // This animates the window and the view the same way as move-window-to-workspace,
            // since the new workspace is a regular workspace by now.
            let monitor = self.active_monitor().unwrap();
            monitor.move_to_workspace(None, idx, activate);
        }
    }

    /// Moves the focused column to a new workspace right below or above the reference workspace.
    ///
    /// Without a reference, uses the active workspace. A reference without an output means the
    /// active output.
    pub fn move_column_to_new_workspace(
        &mut self,
        reference: Option<(Option<Output>, usize)>,
        below: bool,
        focus: bool,
    ) {
        let Some((output, idx)) = self.add_workspace_for_move(reference, below) else {
            return;
        };

        if let Some(output) = output {
            self.move_column_to_output(&output, Some(idx), focus);
        } else {
            let monitor = self.active_monitor().unwrap();
            monitor.move_column_to_workspace(idx, focus);
        }
    }

    /// Adds a workspace right below or above the reference workspace to move the focused window
    /// or column to.
    ///
    /// Returns the workspace's output (`None` for the active output) and index, or `None` if
    /// there's nothing to move.
    fn add_workspace_for_move(
        &mut self,
        reference: Option<(Option<Output>, usize)>,
        below: bool,
    ) -> Option<(Option<Output>, usize)> {
        if let Some(InteractiveMoveState::Moving(_)) = &self.interactive_move {
            return None;
        }

        let MonitorSet::Normal {
            monitors,
            active_monitor_idx,
            ..
        } = &mut self.monitor_set
        else {
            return None;
        };

        // Check this before adding a workspace so that we don't leave a stray empty one.
        monitors[*active_monitor_idx].active_window()?;

        // Sticky windows aren't on any workspace, so they can only move to a different monitor.
        let to_other_monitor = matches!(
            &reference,
            Some((Some(output), _)) if *output != monitors[*active_monitor_idx].output
        );
        if monitors[*active_monitor_idx].sticky_is_active() && !to_other_monitor {
            return None;
        }

        let (mon_idx, ref_idx) = match reference {
            Some((Some(output), ref_idx)) => {
                let mon_idx = monitors.iter().position(|mon| mon.output == output)?;
                (mon_idx, ref_idx)
            }
            Some((None, ref_idx)) => (*active_monitor_idx, ref_idx),
            None => {
                let mon_idx = *active_monitor_idx;
                (mon_idx, monitors[mon_idx].active_workspace_idx)
            }
        };

        let mon = &mut monitors[mon_idx];
        let ref_idx = ref_idx.min(mon.workspaces.len() - 1);
        let idx = if below { ref_idx + 1 } else { ref_idx };
        let new_idx = mon.add_or_reuse_empty_workspace_at(idx);

        let output = (mon_idx != *active_monitor_idx).then(|| mon.output.clone());
        Some((output, new_idx))
    }

    pub fn move_column_to_workspace_up(&mut self, activate: bool) {
        // Sticky windows are on every workspace already.
        if self
            .active_monitor_ref()
            .is_some_and(|mon| mon.sticky_is_active())
        {
            return;
        }

        let Some(monitor) = self.active_monitor() else {
            return;
        };
        monitor.move_column_to_workspace_up(activate);
    }

    pub fn move_column_to_workspace_down(&mut self, activate: bool) {
        // Sticky windows are on every workspace already.
        if self
            .active_monitor_ref()
            .is_some_and(|mon| mon.sticky_is_active())
        {
            return;
        }

        let Some(monitor) = self.active_monitor() else {
            return;
        };
        monitor.move_column_to_workspace_down(activate);
    }

    pub fn move_column_to_workspace(&mut self, idx: usize, activate: bool) {
        // Sticky windows are on every workspace already.
        if self
            .active_monitor_ref()
            .is_some_and(|mon| mon.sticky_is_active())
        {
            return;
        }

        let Some(monitor) = self.active_monitor() else {
            return;
        };
        monitor.move_column_to_workspace(idx, activate);
    }

    pub fn switch_workspace_up(&mut self, animate: bool) {
        let Some(monitor) = self.active_monitor() else {
            return;
        };
        monitor.switch_workspace_up(animate);
    }

    pub fn switch_workspace_down(&mut self, animate: bool) {
        let Some(monitor) = self.active_monitor() else {
            return;
        };
        monitor.switch_workspace_down(animate);
    }

    pub fn switch_workspace(&mut self, idx: usize, animate: bool) {
        let Some(monitor) = self.active_monitor() else {
            return;
        };
        monitor.switch_workspace(idx, animate);
    }

    pub fn switch_workspace_auto_back_and_forth(&mut self, idx: usize, animate: bool) {
        let Some(monitor) = self.active_monitor() else {
            return;
        };
        monitor.switch_workspace_auto_back_and_forth(idx, animate);
    }

    pub fn switch_workspace_previous(&mut self, animate: bool) {
        let Some(monitor) = self.active_monitor() else {
            return;
        };
        monitor.switch_workspace_previous(animate);
    }

    pub fn consume_into_column(&mut self) {
        let Some(workspace) = self.active_workspace_mut() else {
            return;
        };
        workspace.consume_into_column();
    }

    pub fn expel_from_column(&mut self) {
        let Some(workspace) = self.active_workspace_mut() else {
            return;
        };
        workspace.expel_from_column();
    }

    pub fn swap_window_in_direction(&mut self, direction: ScrollDirection, focus: bool) {
        let Some(workspace) = self.active_workspace_mut() else {
            return;
        };
        workspace.swap_window_in_direction(direction, focus);
    }

    pub fn toggle_column_tabbed_display(&mut self) {
        let Some(workspace) = self.active_workspace_mut() else {
            return;
        };
        workspace.toggle_column_tabbed_display();
    }

    pub fn set_column_display(&mut self, display: ColumnDisplay) {
        let Some(workspace) = self.active_workspace_mut() else {
            return;
        };
        workspace.set_column_display(display);
    }

    pub fn center_column(&mut self) {
        let Some(workspace) = self.active_workspace_mut() else {
            return;
        };
        workspace.center_column();
    }

    pub fn center_window(&mut self, id: Option<&W::Id>) {
        if let Some(InteractiveMoveState::Moving(move_)) = &mut self.interactive_move {
            if id.is_none() || id == Some(move_.tile.window().id()) {
                return;
            }
        }

        if let Some(id) = id {
            if self.is_sticky_window(id) {
                return;
            }
        } else if self
            .active_monitor_ref()
            .is_some_and(|mon| mon.sticky_is_active())
        {
            return;
        }

        let workspace = if let Some(id) = id {
            self.workspace_for_window_mut(id)
        } else {
            self.active_workspace_mut()
        };

        let Some(workspace) = workspace else {
            return;
        };
        workspace.center_window(id);
    }

    pub fn center_visible_columns(&mut self) {
        let Some(workspace) = self.active_workspace_mut() else {
            return;
        };
        workspace.center_visible_columns();
    }

    pub fn focus(&self) -> Option<&W> {
        self.focus_with_output().map(|(win, _out)| win)
    }

    pub fn focus_with_output(&self) -> Option<(&W, &Output)> {
        if let Some(InteractiveMoveState::Moving(move_)) = &self.interactive_move {
            return Some((move_.tile.window(), &move_.output));
        }

        let MonitorSet::Normal {
            monitors,
            active_monitor_idx,
            ..
        } = &self.monitor_set
        else {
            return None;
        };

        let mon = &monitors[*active_monitor_idx];
        mon.active_window().map(|win| (win, &mon.output))
    }

    pub fn interactive_moved_window_under(
        &self,
        output: &Output,
        pos_within_output: Point<f64, Logical>,
    ) -> Option<(&W, HitType)> {
        if let Some(InteractiveMoveState::Moving(move_)) = &self.interactive_move {
            if move_.output == *output {
                if self.overview_progress.is_some() {
                    let zoom = self.overview_zoom();
                    let tile_pos = move_.tile_render_location(zoom);
                    let pos_within_tile = (pos_within_output - tile_pos).downscale(zoom);
                    // During the overview animation, we cannot do input hits because we cannot
                    // really represent scaled windows properly.
                    let (win, hit) =
                        HitType::hit_tile(&move_.tile, Point::from((0., 0.)), pos_within_tile)?;
                    Some((win, hit.to_activate()))
                } else {
                    let tile_pos = move_.tile_render_location(1.);
                    HitType::hit_tile(&move_.tile, tile_pos, pos_within_output)
                }
            } else {
                None
            }
        } else {
            None
        }
    }

    /// Returns the window under the cursor and the hit type.
    pub fn window_under(
        &self,
        output: &Output,
        pos_within_output: Point<f64, Logical>,
    ) -> Option<(&W, HitType)> {
        let mon = self.monitor_for_output(output)?;
        mon.window_under(pos_within_output)
    }

    pub fn resize_edges_under(
        &self,
        output: &Output,
        pos_within_output: Point<f64, Logical>,
    ) -> Option<ResizeEdge> {
        let mon = self.monitor_for_output(output)?;
        mon.resize_edges_under(pos_within_output)
    }

    pub fn workspace_under(
        &self,
        extended_bounds: bool,
        output: &Output,
        pos_within_output: Point<f64, Logical>,
    ) -> Option<&Workspace<W>> {
        if self
            .interactive_moved_window_under(output, pos_within_output)
            .is_some()
        {
            return None;
        }

        let mon = self.monitor_for_output(output)?;
        if extended_bounds {
            mon.workspace_under(pos_within_output).map(|(ws, _)| ws)
        } else {
            mon.workspace_under_narrow(pos_within_output)
        }
    }

    pub fn overview_zoom(&self) -> f64 {
        let progress = self.overview_progress.as_ref().map(|p| p.value());
        compute_overview_zoom(&self.options, progress)
    }

    #[cfg(test)]
    fn verify_invariants(&self) {
        use std::collections::HashSet;

        use approx::assert_abs_diff_eq;

        let zoom = self.overview_zoom();

        let mut move_win_id = None;
        if let Some(state) = &self.interactive_move {
            match state {
                InteractiveMoveState::Starting {
                    window_id,
                    pointer_delta: _,
                    pointer_ratio_within_window: _,
                } => {
                    assert!(
                        self.has_window(window_id),
                        "interactive move must be on an existing window"
                    );
                    move_win_id = Some(window_id.clone());
                }
                InteractiveMoveState::Moving(move_) => {
                    assert_eq!(self.clock, move_.tile.clock);
                    assert!(move_.tile.window().pending_sizing_mode().is_normal());

                    move_.tile.verify_invariants();

                    let scale = move_.output.current_scale().fractional_scale();
                    let options = Options::clone(&self.options)
                        .with_merged_layout(move_.output_config.as_ref())
                        .with_merged_layout(move_.workspace_config.as_ref().map(|(_, c)| c))
                        .adjusted_for_scale(scale);
                    assert_eq!(
                        &*move_.tile.options, &options,
                        "interactive moved tile options must be \
                         base options adjusted for output scale"
                    );

                    let tile_pos = move_.tile_render_location(zoom);
                    let rounded_pos = tile_pos.to_physical_precise_round(scale).to_logical(scale);

                    // Tile position must be rounded to physical pixels.
                    assert_abs_diff_eq!(tile_pos.x, rounded_pos.x, epsilon = 1e-5);
                    assert_abs_diff_eq!(tile_pos.y, rounded_pos.y, epsilon = 1e-5);

                    if let Some(alpha) = &move_.tile.alpha_animation {
                        if move_.is_floating {
                            assert_eq!(
                                alpha.anim.to(),
                                1.,
                                "interactively moved floating tile can animate alpha only to 1"
                            );

                            assert!(
                                !alpha.hold_after_done,
                                "interactively moved floating tile \
                                 cannot have held alpha animation"
                            );
                        } else {
                            assert_ne!(
                                alpha.anim.to(),
                                1.,
                                "interactively moved scrolling tile must animate alpha to not 1"
                            );

                            assert!(
                                alpha.hold_after_done,
                                "interactively moved scrolling tile \
                                 must have held alpha animation"
                            );
                        }
                    }
                }
            }
        }

        let mut seen_workspace_id = HashSet::new();
        let mut seen_workspace_name = Vec::<String>::new();

        let (monitors, &primary_idx, &active_monitor_idx) = match &self.monitor_set {
            MonitorSet::Normal {
                monitors,
                primary_idx,
                active_monitor_idx,
            } => (monitors, primary_idx, active_monitor_idx),
            MonitorSet::NoOutputs { workspaces } => {
                for workspace in workspaces {
                    assert!(
                        workspace.has_windows_or_name(),
                        "with no outputs there cannot be empty unnamed workspaces"
                    );

                    assert_eq!(self.clock, workspace.clock);

                    assert_eq!(
                        workspace.base_options, self.options,
                        "workspace base options must be synchronized with layout"
                    );

                    assert!(
                        seen_workspace_id.insert(workspace.id()),
                        "workspace id must be unique"
                    );

                    if let Some(name) = &workspace.name {
                        assert!(
                            !seen_workspace_name
                                .iter()
                                .any(|n| n.eq_ignore_ascii_case(name)),
                            "workspace name must be unique"
                        );
                        seen_workspace_name.push(name.clone());
                    }

                    workspace.verify_invariants(move_win_id.as_ref());
                }

                return;
            }
        };

        assert!(primary_idx < monitors.len());
        assert!(active_monitor_idx < monitors.len());

        let mut saw_view_offset_gesture = false;

        for (idx, monitor) in monitors.iter().enumerate() {
            assert_eq!(self.clock, monitor.clock);
            assert_eq!(
                monitor.base_options, self.options,
                "monitor base options must be synchronized with layout"
            );

            assert_eq!(self.overview_open, monitor.overview_open);
            assert_eq!(
                self.overview_progress.as_ref().map(|p| p.value()),
                monitor.overview_progress_value()
            );

            monitor.verify_invariants();

            for workspace in &monitor.workspaces {
                let preferred =
                    workspace.find_preferred_output(monitors.iter().map(|monitor| &monitor.output));
                let Some(preferred_idx) = preferred else {
                    assert_eq!(
                        idx, primary_idx,
                        "workspace without a connected output candidate must be on the primary monitor"
                    );
                    continue;
                };
                assert_eq!(
                    idx, preferred_idx,
                    "workspace must be on its preferred connected output"
                );
            }

            for workspace in &monitor.workspaces {
                assert!(
                    seen_workspace_id.insert(workspace.id()),
                    "workspace id must be unique"
                );

                if let Some(name) = &workspace.name {
                    assert!(
                        !seen_workspace_name
                            .iter()
                            .any(|n| n.eq_ignore_ascii_case(name)),
                        "workspace name must be unique"
                    );
                    seen_workspace_name.push(name.clone());
                }

                workspace.verify_invariants(move_win_id.as_ref());

                let has_view_offset_gesture = workspace.scrolling().view_offset().is_gesture();
                if self.dnd.is_some() || self.interactive_move.is_some() {
                    // We'd like to check that all workspaces have the gesture here, furthermore we
                    // want to check that they have the gesture only if the interactive move
                    // targets the scrolling layout. However, we cannot do that because we start
                    // and stop the gesture lazily. Otherwise the gesture code would pollute a lot
                    // of places like adding new workspaces, implicitly moving windows between
                    // floating and tiling on fullscreen, etc.
                    //
                    // assert!(
                    //     has_view_offset_gesture,
                    //     "during an interactive move in the scrolling layout, \
                    //      all workspaces should be in a view offset gesture"
                    // );
                } else if saw_view_offset_gesture {
                    assert!(
                        !has_view_offset_gesture,
                        "only one workspace can have an ongoing view offset gesture"
                    );
                }
                saw_view_offset_gesture = has_view_offset_gesture;
            }
        }
    }

    pub fn advance_animations(&mut self) {
        let _span = tracy_client::span!("Layout::advance_animations");

        let mut dnd_scroll = None;
        let mut is_dnd = false;
        if let Some(dnd) = &self.dnd {
            dnd_scroll = Some((dnd.output.clone(), dnd.pointer_pos_within_output, true));
            is_dnd = true;
        }

        if let Some(InteractiveMoveState::Moving(move_)) = &mut self.interactive_move {
            move_.tile.advance_animations();

            if dnd_scroll.is_none() {
                dnd_scroll = Some((
                    move_.output.clone(),
                    move_.pointer_pos_within_output,
                    !move_.is_floating,
                ));
            }
        }

        let is_overview_open = self.overview_open;

        // Scroll the view if needed.
        if let Some((output, pos_within_output, is_scrolling)) = dnd_scroll {
            if let Some(mon) = self.monitor_for_output_mut(&output) {
                let mut scrolled = false;

                let zoom = mon.overview_zoom();
                scrolled |= mon.dnd_scroll_gesture_scroll(pos_within_output, 1. / zoom);

                if is_scrolling {
                    if let Some((ws, geo)) = mon.workspace_under(pos_within_output) {
                        let idx = mon.idx_of_ws(ws.id()).unwrap();
                        let ws = &mut mon.workspaces[idx];
                        // As far as the DnD scroll gesture is concerned, the workspace spans across
                        // the whole monitor horizontally.
                        let ws_pos = Point::from((0., geo.loc.y));
                        scrolled |=
                            ws.dnd_scroll_gesture_scroll(pos_within_output - ws_pos, 1. / zoom);
                    }
                }

                if scrolled {
                    // Don't trigger DnD hold while scrolling.
                    if let Some(dnd) = &mut self.dnd {
                        dnd.hold = None;
                    }
                } else if is_dnd {
                    let target = mon
                        .window_under(pos_within_output)
                        .map(|(win, _)| DndHoldTarget::Window(win.id().clone()))
                        .or_else(|| {
                            mon.workspace_under_narrow(pos_within_output)
                                .map(|ws| DndHoldTarget::Workspace(ws.id()))
                        });

                    let dnd = self.dnd.as_mut().unwrap();
                    if let Some(target) = target {
                        let now = self.clock.now_unadjusted();
                        let start_time = if let Some(hold) = &mut dnd.hold {
                            if hold.target != target {
                                hold.start_time = now;
                            }
                            hold.target = target;
                            hold.start_time
                        } else {
                            let hold = dnd.hold.insert(DndHold {
                                start_time: now,
                                target,
                            });
                            hold.start_time
                        };

                        // Delay copied from gnome-shell.
                        let delay = Duration::from_millis(750);
                        if delay <= now.saturating_sub(start_time) {
                            let hold = dnd.hold.take().unwrap();

                            // Synchronize workspace switch to overview close to get a monotonic
                            // animation.
                            let config = is_overview_open
                                .then_some(self.options.animations.overview_open_close.0);

                            let mon = self.monitor_for_output_mut(&output).unwrap();

                            let ws_idx = match hold.target {
                                DndHoldTarget::Window(id) => mon
                                    .workspaces
                                    .iter_mut()
                                    .position(|ws| ws.activate_window(&id))
                                    .unwrap(),
                                DndHoldTarget::Workspace(id) => mon.idx_of_ws(id).unwrap(),
                            };

                            mon.dnd_scroll_gesture_end();
                            mon.activate_workspace_with_anim_config(ws_idx, config);

                            self.focus_output(&output);

                            if is_overview_open {
                                self.close_overview();
                            }
                        }
                    } else {
                        // No target, reset the hold timer.
                        dnd.hold = None;
                    }
                }
            }
        }

        if let Some(OverviewProgress::Animation(anim)) = &mut self.overview_progress {
            if anim.is_done() {
                if self.overview_open {
                    self.overview_progress = Some(OverviewProgress::Open);
                } else {
                    self.overview_progress = None;
                }
            }
        }

        match &mut self.monitor_set {
            MonitorSet::Normal { monitors, .. } => {
                for mon in monitors {
                    mon.set_overview_progress(self.overview_progress.as_ref());
                    mon.advance_animations();

                    // Sync zoom progress into OutputZoomState each frame.
                    mon.zoom_transition.apply_to_state(&mut mon.zoom_state);

                    mon.zoom_transition.clear_if_done();
                }
            }
            MonitorSet::NoOutputs { workspaces, .. } => {
                for ws in workspaces {
                    ws.advance_animations();
                }
            }
        }
    }

    pub fn are_animations_ongoing(&self, output: Option<&Output>) -> bool {
        // Keep advancing animations if we might need to scroll the view.
        if let Some(dnd) = &self.dnd {
            if output.is_none_or(|output| *output == dnd.output) {
                return true;
            }
        }

        if let Some(InteractiveMoveState::Moving(move_)) = &self.interactive_move {
            if output.is_none_or(|output| *output == move_.output) {
                if move_.tile.are_animations_ongoing() {
                    return true;
                }

                // Keep advancing animations if we might need to scroll the view.
                if !move_.is_floating || self.overview_open {
                    return true;
                }
            }
        }

        if self
            .overview_progress
            .as_ref()
            .is_some_and(|p| p.is_animation())
        {
            return true;
        }

        for mon in self.monitors() {
            if output.is_some_and(|output| mon.output != *output) {
                continue;
            }

            if mon.are_animations_ongoing() {
                return true;
            }

            if mon.zoom_transition.is_animation_ongoing() {
                return true;
            }
        }

        false
    }

    /// Check if a zoom animation is currently ongoing for the given output.
    pub fn is_zoom_animating(&self, output: &Output) -> bool {
        self.monitor_for_output(output)
            .is_some_and(|mon| mon.zoom_transition.is_animation_ongoing())
    }

    pub fn zoom_state_for_output(&self, output: &Output) -> Option<&OutputZoomState> {
        self.monitor_for_output(output).map(|mon| &mon.zoom_state)
    }

    pub fn zoom_state_for_output_mut(&mut self, output: &Output) -> Option<&mut OutputZoomState> {
        self.monitor_for_output_mut(output)
            .map(|mon| &mut mon.zoom_state)
    }

    pub fn zoom_level_for_output(&self, output: &Output) -> f64 {
        self.zoom_state_for_output(output).map_or(1.0, |z| z.level)
    }

    pub fn zoom_focal_for_output(&self, output: &Output) -> Point<f64, Logical> {
        self.zoom_state_for_output(output)
            .map_or(Point::from((0.0, 0.0)), |z| z.focal)
    }

    pub fn zoom_is_active_for_output(&self, output: &Output) -> bool {
        self.zoom_state_for_output(output)
            .is_some_and(|z| z.is_active())
    }

    pub fn zoom_locked_for_output(&self, output: &Output) -> bool {
        self.zoom_state_for_output(output).is_some_and(|z| z.locked)
    }

    pub fn has_zoom_for_output(&self, output: &Output) -> bool {
        self.zoom_state_for_output(output).is_some()
    }

    pub fn zoom_clamp_to_viewport_for_output(
        &self,
        output: &Output,
        pos: Point<f64, Logical>,
        output_geometry: Rectangle<f64, Logical>,
    ) -> Option<Point<f64, Logical>> {
        let zoom_state = self.zoom_state_for_output(output)?;
        if zoom_state.is_active() {
            Some(zoom_state.clamp_to_viewport(pos, output_geometry))
        } else {
            None
        }
    }

    pub fn toggle_zoom_lock(&mut self, output: &Output) -> bool {
        if let Some(zoom_state) = self.zoom_state_for_output_mut(output) {
            let was = zoom_state.locked;
            zoom_state.locked = !was;
            was
        } else {
            false
        }
    }

    /// Update the cursor position on an in-progress zoom animation/gesture.
    ///
    /// Called from niri when the cursor moves while a zoom transition is active,
    /// so `focal_point()` tracks the live cursor and avoids jitter.
    pub fn set_zoom_cursor_pos(&mut self, output: &Output, pos: Point<f64, Logical>) {
        if let Some(mon) = self.monitor_for_output_mut(output) {
            // Store cursor position in zoom state for gesture/animation coordination.
            // The cursor position is used to compute focal points dynamically.
            mon.zoom_transition.set_cursor_pos(pos);
        }
    }

    /// Animate focal point when zoom is unlocked.
    ///
    /// Creates a focal animation from current focal to the cursor-based target.
    /// This provides a smooth transition when unlocking zoom.
    pub fn animate_zoom_unlock(
        &mut self,
        output: &Output,
        cursor_local: Point<f64, Logical>,
        movement_mode: &ZoomMovementMode,
    ) {
        let Some(mon) = self.monitor_for_output_mut(output) else {
            return;
        };

        let current_level = mon.zoom_transition.current_level(mon.zoom_state.level);

        let output_size = mon.view_size();
        let target_focal = if current_level <= 1.0 {
            mon.zoom_state.focal
        } else {
            compute_focal_for_cursor(cursor_local, current_level, output_size, movement_mode)
        };

        let current_focal = mon.zoom_state.focal;

        let focal_changed = (current_focal.x - target_focal.x).abs() > 0.5
            || (current_focal.y - target_focal.y).abs() > 0.5;

        if !focal_changed {
            return;
        }

        let focal_anim_config = mon.options.animations.zoom_focal_pan.0;

        let focal_anim = ZoomFocalAnimation::new(
            mon.clock.clone(),
            current_focal,
            target_focal,
            focal_anim_config,
        );

        mon.zoom_transition.set_focal_animation(Some(focal_anim));
        mon.zoom_transition.begin_transition_from_state(
            &mut mon.zoom_state,
            current_level,
            current_focal,
        );
    }

    fn project_insert_workspace_render_geo(
        mon: &Monitor<W>,
        insert_ws: InsertWorkspace,
        geo: Rectangle<f64, Logical>,
    ) -> Option<Rectangle<f64, Logical>> {
        match insert_ws {
            InsertWorkspace::Existing(_) => Some(geo),
            InsertWorkspace::NewAt(ws_idx) => mon.workspaces_render_geo().nth(ws_idx),
        }
    }

    fn snap_floating_move_axis(raw_pos: f64, targets: [f64; 2]) -> f64 {
        targets
            .into_iter()
            .filter(|target| (raw_pos - *target).abs() <= FLOATING_MOVE_SNAP_THRESHOLD)
            .min_by(|a, b| (raw_pos - *a).abs().total_cmp(&(raw_pos - *b).abs()))
            .unwrap_or(raw_pos)
    }

    fn compute_floating_move_hint_geometry(
        &self,
        move_: &InteractiveMoveData<W>,
    ) -> Option<FloatingMoveHintGeometry> {
        if !move_.is_floating {
            return None;
        }

        let mon = self.monitor_for_output(&move_.output)?;
        let zoom = mon.overview_zoom();
        let raw_tile_render_loc = move_.raw_tile_render_location(zoom);
        let (insert_ws, geo) = mon.insert_position(move_.pointer_pos_within_output);
        let ws_geo = Self::project_insert_workspace_render_geo(mon, insert_ws, geo)?;

        let working_area = mon.working_area();
        let scale = move_.output.current_scale().fractional_scale();
        let hinted_pos = floating::default_tile_pos_in_area(
            working_area,
            move_.tile.tile_size(),
            move_.tile.window().rules(),
        );
        let target_rect = Rectangle::new(
            ws_geo.loc + hinted_pos.upscale(zoom),
            move_.tile.tile_size().upscale(zoom),
        )
        .to_physical_precise_round(scale)
        .to_logical(scale);
        let centered_tile_render_loc = Rectangle::new(
            ws_geo.loc
                + floating::default_tile_pos_in_area(
                    working_area,
                    move_.tile.tile_size(),
                    &ResolvedWindowRules::default(),
                )
                .upscale(zoom),
            move_.tile.tile_size().upscale(zoom),
        )
        .to_physical_precise_round(scale)
        .to_logical(scale)
        .loc;

        let center = working_area.loc + working_area.size.to_point().downscale(2.);
        let center = (ws_geo.loc + center.upscale(zoom))
            .to_physical_precise_round(scale)
            .to_logical(scale);

        let mut snapped_tile_render_loc = raw_tile_render_loc;
        if move_.snap_enabled {
            snapped_tile_render_loc.x = Self::snap_floating_move_axis(
                raw_tile_render_loc.x,
                [target_rect.loc.x, centered_tile_render_loc.x],
            );
            snapped_tile_render_loc.y = Self::snap_floating_move_axis(
                raw_tile_render_loc.y,
                [target_rect.loc.y, centered_tile_render_loc.y],
            );
        }

        Some(FloatingMoveHintGeometry {
            target_rect,
            center,
            snapped_tile_render_loc,
        })
    }

    fn refresh_interactive_move_hint(&mut self, output: Option<&Output>) {
        if !matches!(self.interactive_move, Some(InteractiveMoveState::Moving(_))) {
            return;
        }

        let Some(InteractiveMoveState::Moving(mut move_)) = self.interactive_move.take() else {
            unreachable!()
        };
        if output.is_some_and(|out| &move_.output != out) {
            self.interactive_move = Some(InteractiveMoveState::Moving(move_));
            return;
        }

        if let Some(geometry) = self.compute_floating_move_hint_geometry(&move_) {
            move_
                .floating_hint
                .get_or_insert_with(FloatingMoveHint::default)
                .update(geometry);
        } else {
            move_.floating_hint = None;
        }

        self.interactive_move = Some(InteractiveMoveState::Moving(move_));
    }

    pub fn update_render_elements(&mut self, output: Option<&Output>) {
        let _span = tracy_client::span!("Layout::update_render_elements");

        self.update_render_elements_time = self.clock.now();
        self.refresh_interactive_move_hint(output);

        let zoom = match &self.interactive_move {
            Some(InteractiveMoveState::Moving(move_)) => self
                .monitor_for_output(&move_.output)
                .map_or_else(|| self.overview_zoom(), Monitor::overview_zoom),
            _ => self.overview_zoom(),
        };
        if let Some(InteractiveMoveState::Moving(move_)) = &mut self.interactive_move {
            if output.is_none_or(|output| move_.output == *output) {
                let pos_within_output = move_.tile_render_location(zoom);

                // We're not on any specific workspace so we can't compute a "workspace view" rect.
                // Let's instead compute a rect relative to the output.
                //
                // FIXME: we could make the colors match up better in the overview by figuring out
                // where a centered workspace would currently be, and computing the view rect
                // against that. Since most of the time the dragged window will be on a centered
                // workspace.
                let view_rect =
                    Rectangle::new(pos_within_output.upscale(-1.), output_size(&move_.output))
                        .downscale(zoom);

                move_.tile.update_render_elements(true, view_rect);
            }
        }

        self.update_insert_hint(output);

        let MonitorSet::Normal {
            monitors,
            active_monitor_idx,
            ..
        } = &mut self.monitor_set
        else {
            if output.is_some() {
                error!("update_render_elements called with no monitors but Some output");
            }
            return;
        };

        for (idx, mon) in monitors.iter_mut().enumerate() {
            if output.is_none_or(|output| mon.output == *output) {
                let is_active = self.is_active
                    && idx == *active_monitor_idx
                    && !matches!(self.interactive_move, Some(InteractiveMoveState::Moving(_)));
                mon.set_overview_progress(self.overview_progress.as_ref());
                mon.update_render_elements(is_active);
            }
        }
    }

    pub fn update_shaders(&mut self) {
        if let Some(InteractiveMoveState::Moving(move_)) = &mut self.interactive_move {
            move_.tile.update_shaders();
        }

        match &mut self.monitor_set {
            MonitorSet::Normal { monitors, .. } => {
                for mon in monitors {
                    mon.update_shaders();
                }
            }
            MonitorSet::NoOutputs { workspaces, .. } => {
                for ws in workspaces {
                    ws.update_shaders();
                }
            }
        }
    }

    fn update_insert_hint(&mut self, output: Option<&Output>) {
        let _span = tracy_client::span!("Layout::update_insert_hint");

        for mon in self.monitors_mut() {
            mon.insert_hint = None;
        }

        if !matches!(self.interactive_move, Some(InteractiveMoveState::Moving(_))) {
            return;
        }
        let Some(InteractiveMoveState::Moving(move_)) = self.interactive_move.take() else {
            unreachable!()
        };
        if output.is_some_and(|out| &move_.output != out) {
            self.interactive_move = Some(InteractiveMoveState::Moving(move_));
            return;
        }

        let _span = tracy_client::span!("Layout::update_insert_hint::update");

        if move_.is_floating {
            self.interactive_move = Some(InteractiveMoveState::Moving(move_));
            return;
        }

        if let Some(mon) = self.monitor_for_output_mut(&move_.output) {
            let zoom = mon.overview_zoom();
            let (insert_ws, geo) = mon.insert_position(move_.pointer_pos_within_output);
            match insert_ws {
                InsertWorkspace::Existing(ws_id) => {
                    let idx = mon.idx_of_ws(ws_id).unwrap();
                    let ws = &mut mon.workspaces[idx];
                    let pos_within_workspace =
                        (move_.pointer_pos_within_output - geo.loc).downscale(zoom);
                    let position = ws.scrolling_insert_position(pos_within_workspace);

                    let border_width = move_.tile.effective_border_width().unwrap_or(0.);
                    let corner_radius = move_
                        .tile
                        .window()
                        .geometry_corner_radius()
                        .expanded_by(border_width as f32);
                    mon.insert_hint = Some(InsertHint {
                        workspace: insert_ws,
                        position,
                        corner_radius,
                    });
                }
                InsertWorkspace::NewAt(_) => {
                    mon.insert_hint = Some(InsertHint {
                        workspace: insert_ws,
                        position: InsertPosition::NewColumn(0),
                        corner_radius: CornerRadius::default(),
                    });
                }
            }
        }

        self.interactive_move = Some(InteractiveMoveState::Moving(move_));
    }

    pub fn ensure_named_workspace(&mut self, ws_config: &WorkspaceConfig) {
        if self.find_workspace_by_name(&ws_config.name.0).is_some() {
            return;
        }

        let clock = self.clock.clone();
        let options = self.options.clone();

        match &mut self.monitor_set {
            MonitorSet::Normal {
                monitors,
                primary_idx,
                active_monitor_idx,
            } => {
                let mon_idx = if ws_config.open_on_output.is_empty() {
                    *active_monitor_idx
                } else {
                    ws_config
                        .open_on_output
                        .iter()
                        .find_map(|name| {
                            monitors
                                .iter()
                                .position(|monitor| output_matches_name(&monitor.output, name))
                        })
                        .unwrap_or(*primary_idx)
                };
                let mon = &mut monitors[mon_idx];

                let ws = Workspace::new_with_config(
                    mon.output.clone(),
                    Some(ws_config.clone()),
                    clock,
                    options,
                );
                mon.insert_workspace(ws, 0, false);
            }
            MonitorSet::NoOutputs { workspaces } => {
                let ws =
                    Workspace::new_with_config_no_outputs(Some(ws_config.clone()), clock, options);
                workspaces.insert(0, ws);
            }
        }
    }

    pub fn update_config(&mut self, config: &Config) {
        // Update workspace-specific config for all named workspaces.
        for ws in self.workspaces_mut() {
            let Some(name) = ws.name() else { continue };
            if let Some(config) = config.workspaces.iter().find(|w| &w.name.0 == name) {
                ws.update_layout_config(config.layout.clone().map(|x| x.0));
            }
        }

        self.update_options(Options::from_config(config));
    }

    fn update_options(&mut self, options: Options) {
        let options = Rc::new(options);

        if let Some(InteractiveMoveState::Moving(move_)) = &mut self.interactive_move {
            let view_size = output_size(&move_.output);
            let scale = move_.output.current_scale().fractional_scale();
            let options = Options::clone(&options)
                .with_merged_layout(move_.output_config.as_ref())
                .with_merged_layout(move_.workspace_config.as_ref().map(|(_, c)| c))
                .adjusted_for_scale(scale);
            move_.tile.update_config(view_size, scale, Rc::new(options));
        }

        match &mut self.monitor_set {
            MonitorSet::Normal { monitors, .. } => {
                for mon in monitors {
                    mon.update_config(options.clone());
                }
            }
            MonitorSet::NoOutputs { workspaces } => {
                for ws in workspaces {
                    ws.update_config(options.clone());
                }
            }
        }

        self.options = options;
        self.refresh_interactive_move_hint(None);
    }

    pub fn toggle_width(&mut self, forwards: bool) {
        if !self.applying_linked_mirror_sync {
            if let Some(window) = self.linked_mirror_real_target_for_focus() {
                self.toggle_window_width(Some(&window), forwards);
                return;
            }
        }

        let sync_root = (!self.applying_linked_mirror_sync)
            .then(|| self.linked_mirror_sync_root_for_focus())
            .flatten();

        // Like toggle_window_width(), this doesn't apply to sticky windows.
        if self
            .active_monitor_ref()
            .is_some_and(|mon| mon.sticky_is_active())
        {
            return;
        }

        let Some(workspace) = self.active_workspace_mut() else {
            return;
        };
        workspace.toggle_width(forwards);

        if let Some(source) = sync_root {
            self.sync_linked_mirrors_from_real(&source);
        }
    }

    pub fn toggle_window_width(&mut self, window: Option<&W::Id>, forwards: bool) {
        if !self.applying_linked_mirror_sync {
            let routed = if let Some(window) = window {
                self.linked_mirror_real_target(window)
            } else {
                self.linked_mirror_real_target_for_focus()
            };
            if let Some(window) = routed {
                self.toggle_window_width(Some(&window), forwards);
                return;
            }
        }

        let sync_root = (!self.applying_linked_mirror_sync)
            .then(|| {
                window
                    .and_then(|window| self.linked_mirror_sync_root_for_window(window))
                    .or_else(|| self.linked_mirror_sync_root_for_focus())
            })
            .flatten();

        if let Some(InteractiveMoveState::Moving(move_)) = &mut self.interactive_move {
            if window.is_none() || window == Some(move_.tile.window().id()) {
                return;
            }
        }

        if let Some(window) = window {
            if self.is_sticky_window(window) {
                return;
            }
        } else if self
            .active_monitor_ref()
            .is_some_and(|mon| mon.sticky_is_active())
        {
            return;
        }

        let workspace = if let Some(window) = window {
            self.workspace_for_window_mut(window)
        } else {
            self.active_workspace_mut()
        };

        let Some(workspace) = workspace else {
            return;
        };
        workspace.toggle_window_width(window, forwards);

        if let Some(source) = sync_root {
            self.sync_linked_mirrors_from_real(&source);
        }
    }

    pub fn toggle_window_height(&mut self, window: Option<&W::Id>, forwards: bool) {
        if !self.applying_linked_mirror_sync {
            let routed = if let Some(window) = window {
                self.linked_mirror_real_target(window)
            } else {
                self.linked_mirror_real_target_for_focus()
            };
            if let Some(window) = routed {
                self.toggle_window_height(Some(&window), forwards);
                return;
            }
        }

        let sync_root = (!self.applying_linked_mirror_sync)
            .then(|| {
                window
                    .and_then(|window| self.linked_mirror_sync_root_for_window(window))
                    .or_else(|| self.linked_mirror_sync_root_for_focus())
            })
            .flatten();

        if let Some(InteractiveMoveState::Moving(move_)) = &mut self.interactive_move {
            if window.is_none() || window == Some(move_.tile.window().id()) {
                return;
            }
        }

        if let Some(window) = window {
            if self.is_sticky_window(window) {
                return;
            }
        } else if self
            .active_monitor_ref()
            .is_some_and(|mon| mon.sticky_is_active())
        {
            return;
        }

        let workspace = if let Some(window) = window {
            self.workspace_for_window_mut(window)
        } else {
            self.active_workspace_mut()
        };

        let Some(workspace) = workspace else {
            return;
        };
        workspace.toggle_window_height(window, forwards);

        if let Some(source) = sync_root {
            self.sync_linked_mirrors_from_real(&source);
        }
    }

    pub fn toggle_full_width(&mut self) {
        if !self.applying_linked_mirror_sync {
            if let Some(window) = self.linked_mirror_real_target_for_focus() {
                self.toggle_full_width_for_window(&window);
                self.sync_linked_mirrors_from_real(&window);
                return;
            }
        }

        let sync_root = (!self.applying_linked_mirror_sync)
            .then(|| self.linked_mirror_sync_root_for_focus())
            .flatten();

        // Sticky windows have no column.
        if self
            .active_monitor_ref()
            .is_some_and(|mon| mon.sticky_is_active())
        {
            return;
        }

        let Some(workspace) = self.active_workspace_mut() else {
            return;
        };
        workspace.toggle_full_width();

        if let Some(source) = sync_root {
            self.sync_linked_mirrors_from_real(&source);
        }
    }

    pub fn set_column_width(&mut self, change: SizeChange) {
        if !self.applying_linked_mirror_sync {
            if let Some(window) = self.linked_mirror_real_target_for_focus() {
                self.set_window_width(Some(&window), change);
                return;
            }
        }

        let sync_root = (!self.applying_linked_mirror_sync)
            .then(|| self.linked_mirror_sync_root_for_focus())
            .flatten();

        // Like set_window_width(), this doesn't apply to sticky windows.
        if self
            .active_monitor_ref()
            .is_some_and(|mon| mon.sticky_is_active())
        {
            return;
        }

        let Some(workspace) = self.active_workspace_mut() else {
            return;
        };
        workspace.set_column_width(change);

        if let Some(source) = sync_root {
            self.sync_linked_mirrors_from_real(&source);
        }
    }

    pub fn set_window_width(&mut self, window: Option<&W::Id>, change: SizeChange) {
        if !self.applying_linked_mirror_sync {
            let routed = if let Some(window) = window {
                self.linked_mirror_real_target(window)
            } else {
                self.linked_mirror_real_target_for_focus()
            };
            if let Some(window) = routed {
                self.set_window_width(Some(&window), change);
                return;
            }
        }

        let sync_root = (!self.applying_linked_mirror_sync)
            .then(|| {
                window
                    .and_then(|window| self.linked_mirror_sync_root_for_window(window))
                    .or_else(|| self.linked_mirror_sync_root_for_focus())
            })
            .flatten();

        if let Some(InteractiveMoveState::Moving(move_)) = &mut self.interactive_move {
            if window.is_none() || window == Some(move_.tile.window().id()) {
                return;
            }
        }

        if let Some(window) = window {
            if self.is_sticky_window(window) && !self.applying_linked_mirror_sync {
                return;
            }
        } else if self
            .active_monitor_ref()
            .is_some_and(|mon| mon.sticky_is_active())
            && !self.applying_linked_mirror_sync
        {
            return;
        }

        if let Some(window) = window {
            if self.applying_linked_mirror_sync {
                if let MonitorSet::Normal { monitors, .. } = &mut self.monitor_set {
                    if let Some(mon) = monitors
                        .iter_mut()
                        .find(|mon| mon.sticky_has_window(window))
                    {
                        mon.sticky.set_window_width(Some(window), change, true);
                        return;
                    }
                }
            }
        }

        let workspace = if let Some(window) = window {
            self.workspace_for_window_mut(window)
        } else {
            self.active_workspace_mut()
        };

        let Some(workspace) = workspace else {
            return;
        };
        workspace.set_window_width(window, change);

        if let Some(source) = sync_root {
            self.sync_linked_mirrors_from_real(&source);
        }
    }

    pub fn set_window_height(&mut self, window: Option<&W::Id>, change: SizeChange) {
        if !self.applying_linked_mirror_sync {
            let routed = if let Some(window) = window {
                self.linked_mirror_real_target(window)
            } else {
                self.linked_mirror_real_target_for_focus()
            };
            if let Some(window) = routed {
                self.set_window_height(Some(&window), change);
                return;
            }
        }

        let sync_root = (!self.applying_linked_mirror_sync)
            .then(|| {
                window
                    .and_then(|window| self.linked_mirror_sync_root_for_window(window))
                    .or_else(|| self.linked_mirror_sync_root_for_focus())
            })
            .flatten();

        if let Some(InteractiveMoveState::Moving(move_)) = &mut self.interactive_move {
            if window.is_none() || window == Some(move_.tile.window().id()) {
                return;
            }
        }

        if let Some(window) = window {
            if self.is_sticky_window(window) && !self.applying_linked_mirror_sync {
                return;
            }
        } else if self
            .active_monitor_ref()
            .is_some_and(|mon| mon.sticky_is_active())
            && !self.applying_linked_mirror_sync
        {
            return;
        }

        if let Some(window) = window {
            if self.applying_linked_mirror_sync {
                if let MonitorSet::Normal { monitors, .. } = &mut self.monitor_set {
                    if let Some(mon) = monitors
                        .iter_mut()
                        .find(|mon| mon.sticky_has_window(window))
                    {
                        mon.sticky.set_window_height(Some(window), change, true);
                        return;
                    }
                }
            }
        }

        let workspace = if let Some(window) = window {
            self.workspace_for_window_mut(window)
        } else {
            self.active_workspace_mut()
        };

        let Some(workspace) = workspace else {
            return;
        };
        workspace.set_window_height(window, change);

        if let Some(source) = sync_root {
            self.sync_linked_mirrors_from_real(&source);
        }
    }

    pub fn reset_window_height(&mut self, window: Option<&W::Id>) {
        if !self.applying_linked_mirror_sync {
            let routed = if let Some(window) = window {
                self.linked_mirror_real_target(window)
            } else {
                self.linked_mirror_real_target_for_focus()
            };
            if let Some(window) = routed {
                self.reset_window_height(Some(&window));
                return;
            }
        }

        let sync_root = (!self.applying_linked_mirror_sync)
            .then(|| {
                window
                    .and_then(|window| self.linked_mirror_sync_root_for_window(window))
                    .or_else(|| self.linked_mirror_sync_root_for_focus())
            })
            .flatten();

        if let Some(InteractiveMoveState::Moving(move_)) = &mut self.interactive_move {
            if window.is_none() || window == Some(move_.tile.window().id()) {
                return;
            }
        }

        if let Some(window) = window {
            if self.is_sticky_window(window) {
                return;
            }
        } else if self
            .active_monitor_ref()
            .is_some_and(|mon| mon.sticky_is_active())
        {
            return;
        }

        let workspace = if let Some(window) = window {
            self.workspace_for_window_mut(window)
        } else {
            self.active_workspace_mut()
        };

        let Some(workspace) = workspace else {
            return;
        };
        workspace.reset_window_height(window);

        if let Some(source) = sync_root {
            self.sync_linked_mirrors_from_real(&source);
        }
    }

    pub fn expand_column_to_available_width(&mut self) {
        // Sticky windows have no column.
        if self
            .active_monitor_ref()
            .is_some_and(|mon| mon.sticky_is_active())
        {
            return;
        }

        let Some(workspace) = self.active_workspace_mut() else {
            return;
        };
        workspace.expand_column_to_available_width();
    }

    pub fn toggle_window_floating(&mut self, window: Option<&W::Id>) {
        // Floating toggles of an interactively moved linked mirror apply to the move itself, and
        // propagate to the real window when the move ends.
        if !self.applying_linked_mirror_sync && !self.targets_interactively_moved_window(window) {
            let routed = if let Some(window) = window {
                self.linked_mirror_real_target(window)
            } else {
                self.linked_mirror_real_target_for_focus()
            };
            if let Some(window) = routed {
                self.toggle_window_floating(Some(&window));
                return;
            }
        }

        let sync_root = (!self.applying_linked_mirror_sync)
            .then(|| {
                window
                    .and_then(|window| self.linked_mirror_sync_root_for_window(window))
                    .or_else(|| self.linked_mirror_sync_root_for_focus())
            })
            .flatten();

        let mut refresh_hint = None;
        if let Some(state) = self.interactive_move.take() {
            match state {
                InteractiveMoveState::Moving(mut move_)
                    if window.is_none() || window == Some(move_.tile.window().id()) =>
                {
                    if move_.is_sticky {
                        self.interactive_move = Some(InteractiveMoveState::Moving(move_));
                        return;
                    }

                    move_.is_floating = !move_.is_floating;

                    // When going to floating, restore the floating window size.
                    if move_.is_floating {
                        let floating_size = move_.tile.floating_window_size;
                        let size = {
                            let win = move_.tile.window();
                            let mut size = floating_size
                                .unwrap_or_else(|| win.expected_size().unwrap_or_default());

                            // Apply min/max size window rules. If requesting a concrete size,
                            // apply completely; if requesting (0, 0), apply only when min/max
                            // results in a fixed size.
                            let min_size = win.min_size();
                            let max_size = win.max_size();
                            size.w = ensure_min_max_size_maybe_zero(size.w, min_size.w, max_size.w);
                            size.h = ensure_min_max_size_maybe_zero(size.h, min_size.h, max_size.h);
                            size
                        };

                        move_.tile.request_window_size_once(size, true);

                        // Animate the tile back to opaque.
                        move_.tile.animate_alpha(
                            INTERACTIVE_MOVE_ALPHA,
                            1.,
                            self.options.animations.window_movement.0,
                        );

                        // Unlock the view on the workspaces.
                        for ws in self.workspaces_mut() {
                            ws.dnd_scroll_gesture_end();
                        }
                    } else {
                        // Animate the tile back to semitransparent.
                        move_.tile.animate_alpha(
                            1.,
                            INTERACTIVE_MOVE_ALPHA,
                            self.options.animations.window_movement.0,
                        );
                        move_.tile.hold_alpha_animation_after_done();
                    }

                    refresh_hint = Some(move_.output.clone());
                    self.interactive_move = Some(InteractiveMoveState::Moving(move_));
                }
                state => {
                    self.interactive_move = Some(state);
                }
            }
        }
        if let Some(output) = refresh_hint.as_ref() {
            self.refresh_interactive_move_hint(Some(output));
            return;
        }

        if let Some(window) = window {
            if self.is_sticky_window(window) {
                return;
            }
        } else if self
            .active_monitor_ref()
            .is_some_and(|mon| mon.sticky_is_active())
        {
            return;
        }

        let workspace = if let Some(window) = window {
            self.workspace_for_window_mut(window)
        } else {
            self.active_workspace_mut()
        };

        let Some(workspace) = workspace else {
            return;
        };
        workspace.toggle_window_floating(window);

        if let Some(source) = sync_root {
            self.sync_linked_mirrors_from_real(&source);
        }
    }

    pub fn toggle_window_sticky(&mut self, window: Option<&W::Id>) {
        if !self.applying_linked_mirror_sync {
            let routed = if let Some(window) = window {
                self.linked_mirror_real_target(window)
            } else {
                self.linked_mirror_real_target_for_focus()
            };
            if let Some(window) = routed {
                self.toggle_window_sticky(Some(&window));
                return;
            }
        }

        let sync_root = (!self.applying_linked_mirror_sync)
            .then(|| {
                window
                    .and_then(|window| self.linked_mirror_sync_root_for_window(window))
                    .or_else(|| self.linked_mirror_sync_root_for_focus())
            })
            .flatten();

        if let Some(InteractiveMoveState::Moving(move_)) = &mut self.interactive_move {
            if window.is_none() || window == Some(move_.tile.window().id()) {
                return;
            }
        }

        let target_id = if let Some(window) = window {
            window.clone()
        } else {
            let Some((win, _)) = self.focus_with_output() else {
                return;
            };
            win.id().clone()
        };

        let MonitorSet::Normal {
            monitors,
            active_monitor_idx,
            ..
        } = &mut self.monitor_set
        else {
            return;
        };

        if let Some((mon_idx, _)) = monitors
            .iter()
            .enumerate()
            .find(|(_, mon)| mon.sticky_has_window(&target_id))
        {
            let activate = monitors[mon_idx]
                .active_window()
                .is_some_and(|win| win.id() == &target_id);
            let Some(mut removed) = monitors[mon_idx].remove_sticky_tile(&target_id) else {
                return;
            };
            removed.tile.stop_move_animations();

            let restore_info = removed.tile.sticky_restore_info.take();
            let (target_mon_idx, target_ws_idx) = restore_info
                .as_ref()
                .and_then(|info| {
                    monitors
                        .iter()
                        .enumerate()
                        .find_map(|(candidate_mon_idx, mon)| {
                            mon.workspaces
                                .iter()
                                .position(|ws| ws.id() == info.workspace_id)
                                .map(|candidate_ws_idx| (candidate_mon_idx, candidate_ws_idx))
                        })
                })
                .unwrap_or((mon_idx, monitors[mon_idx].active_workspace_idx));

            let target_ws_id = monitors[target_mon_idx].workspaces[target_ws_idx].id();
            let activate_window = if activate {
                ActivateWindow::Yes
            } else {
                ActivateWindow::No
            };

            let restore_position = restore_info.as_ref().map(|info| info.position.clone());
            let restore_column_mate = restore_info
                .as_ref()
                .and_then(|info| info.column_mate.clone());

            match restore_position {
                Some(StickyRestorePosition::Tiling {
                    column_idx,
                    tile_idx,
                }) => {
                    let target_ws = &monitors[target_mon_idx].workspaces[target_ws_idx];
                    // Only go back into a column if the window shared it with another window that
                    // is still there; otherwise we'd stack it into an unrelated column.
                    let mate_column = restore_column_mate
                        .as_ref()
                        .and_then(|mate| target_ws.tiling_column_idx_of(mate))
                        .and_then(|idx| Some((idx, target_ws.tiling_column_len(idx)?)));
                    let column_count = target_ws.scrolling().columns().count();

                    if let Some((mate_column_idx, col_len)) = mate_column {
                        monitors[target_mon_idx].add_tile_to_column(
                            target_ws_idx,
                            mate_column_idx,
                            Some(tile_idx.min(col_len)),
                            removed.tile,
                            activate,
                            true,
                        );
                    } else {
                        monitors[target_mon_idx].add_tile(
                            removed.tile,
                            MonitorAddWindowTarget::Workspace {
                                id: target_ws_id,
                                column_idx: Some(column_idx.min(column_count)),
                            },
                            activate_window,
                            true,
                            removed.width,
                            removed.is_full_width,
                            false,
                            None,
                        );
                    }
                }
                _ => {
                    monitors[target_mon_idx].add_tile(
                        removed.tile,
                        MonitorAddWindowTarget::Workspace {
                            id: target_ws_id,
                            column_idx: None,
                        },
                        activate_window,
                        true,
                        removed.width,
                        removed.is_full_width,
                        true,
                        None,
                    );
                }
            }

            if activate {
                monitors[target_mon_idx].focus_workspace();
                *active_monitor_idx = target_mon_idx;
            }

            if let Some(source) = sync_root.as_ref() {
                self.sync_linked_mirrors_from_real(source);
            }

            return;
        }

        let Some((mon_idx, ws_idx)) = monitors.iter().enumerate().find_map(|(mon_idx, mon)| {
            mon.workspaces
                .iter()
                .position(|ws| ws.has_window(&target_id))
                .map(|ws_idx| (mon_idx, ws_idx))
        }) else {
            return;
        };

        let mon = &mut monitors[mon_idx];
        let target_is_active = mon
            .active_window()
            .is_some_and(|win| win.id() == &target_id);

        let ws = &mut mon.workspaces[ws_idx];
        let restore_info =
            ws.sticky_restore_info_for_window(&target_id)
                .unwrap_or(StickyRestoreInfo {
                    workspace_id: ws.id(),
                    position: StickyRestorePosition::Floating,
                    column_mate: None,
                });

        if !ws.is_floating(&target_id) {
            ws.set_window_floating(Some(&target_id), true);
        }

        let mut removed = ws.remove_tile(&target_id, Transaction::new());
        removed.tile.stop_move_animations();
        removed.tile.sticky_restore_info = Some(restore_info);

        mon.add_sticky_tile(removed.tile, target_is_active);

        // The window's workspace may have become empty.
        if mon.workspace_switch.is_none() {
            mon.clean_up_workspaces();
        }

        if target_is_active {
            *active_monitor_idx = mon_idx;
        }

        if let Some(source) = sync_root.as_ref() {
            self.sync_linked_mirrors_from_real(source);
        }
    }

    pub fn set_window_floating(&mut self, window: Option<&W::Id>, floating: bool) {
        if !self.applying_linked_mirror_sync && !self.targets_interactively_moved_window(window) {
            let routed = if let Some(window) = window {
                self.linked_mirror_real_target(window)
            } else {
                self.linked_mirror_real_target_for_focus()
            };
            if let Some(window) = routed {
                self.set_window_floating(Some(&window), floating);
                return;
            }
        }

        let sync_root = (!self.applying_linked_mirror_sync)
            .then(|| {
                window
                    .and_then(|window| self.linked_mirror_sync_root_for_window(window))
                    .or_else(|| self.linked_mirror_sync_root_for_focus())
            })
            .flatten();

        if let Some(InteractiveMoveState::Moving(move_)) = &mut self.interactive_move {
            if window.is_none() || window == Some(move_.tile.window().id()) {
                if move_.is_sticky {
                    return;
                }

                if move_.is_floating != floating {
                    self.toggle_window_floating(window);
                }
                return;
            }
        }

        if let MonitorSet::Normal {
            monitors,
            active_monitor_idx,
            ..
        } = &mut self.monitor_set
        {
            if let Some(window) = window {
                if monitors.iter().any(|mon| mon.sticky_has_window(window)) {
                    return;
                }
            } else if monitors[*active_monitor_idx].sticky_is_active() {
                return;
            }
        }

        let workspace = if let Some(window) = window {
            self.workspace_for_window_mut(window)
        } else {
            self.active_workspace_mut()
        };

        let Some(workspace) = workspace else {
            return;
        };
        workspace.set_window_floating(window, floating);

        if let Some(source) = sync_root {
            self.sync_linked_mirrors_from_real(&source);
        }
    }

    pub fn focus_floating(&mut self) {
        let MonitorSet::Normal {
            monitors,
            active_monitor_idx,
            ..
        } = &mut self.monitor_set
        else {
            return;
        };

        let mon = &mut monitors[*active_monitor_idx];
        let sticky_is_active = mon.sticky_is_active();
        let active_workspace_idx = mon.active_workspace_idx;
        if mon.workspaces[active_workspace_idx].floating_is_active() {
            return;
        }

        if mon.workspaces[active_workspace_idx].has_floating_windows() {
            if sticky_is_active {
                mon.focus_workspace();
            }
            mon.workspaces[active_workspace_idx].focus_floating();
            return;
        }

        let Some(window) = mon.sticky.active_window().map(|window| window.id().clone()) else {
            return;
        };
        mon.activate_sticky_window_without_raising(&window);
    }

    pub fn focus_tiling(&mut self) {
        let MonitorSet::Normal {
            monitors,
            active_monitor_idx,
            ..
        } = &mut self.monitor_set
        else {
            return;
        };

        let mon = &mut monitors[*active_monitor_idx];
        if mon.sticky_is_active() {
            mon.focus_workspace();
        }

        let workspace = &mut mon.workspaces[mon.active_workspace_idx];
        workspace.focus_tiling();
    }

    pub fn switch_focus_floating_tiling(&mut self) {
        let MonitorSet::Normal {
            monitors,
            active_monitor_idx,
            ..
        } = &mut self.monitor_set
        else {
            return;
        };

        let mon = &mut monitors[*active_monitor_idx];
        let sticky_is_active = mon.sticky_is_active();
        let active_workspace_idx = mon.active_workspace_idx;
        if mon.workspaces[active_workspace_idx].has_floating_windows() {
            if sticky_is_active {
                mon.focus_workspace();
                mon.workspaces[active_workspace_idx].focus_floating();
            } else {
                mon.workspaces[active_workspace_idx].switch_focus_floating_tiling();
            }
            return;
        }

        if sticky_is_active {
            mon.focus_workspace();
            mon.workspaces[mon.active_workspace_idx].focus_tiling();
            return;
        }

        let Some(window) = mon.sticky.active_window().map(|window| window.id().clone()) else {
            return;
        };
        mon.activate_sticky_window_without_raising(&window);
    }

    pub fn move_floating_window(
        &mut self,
        id: Option<&W::Id>,
        x: PositionChange,
        y: PositionChange,
        animate: bool,
    ) {
        if let Some(InteractiveMoveState::Moving(move_)) = &mut self.interactive_move {
            if id.is_none() || id == Some(move_.tile.window().id()) {
                return;
            }
        }

        if let MonitorSet::Normal {
            monitors,
            active_monitor_idx,
            ..
        } = &mut self.monitor_set
        {
            if let Some(id) = id {
                if let Some(mon) = monitors.iter_mut().find(|mon| mon.sticky_has_window(id)) {
                    mon.sticky.move_window(Some(id), x, y, animate);
                    mon.activate_sticky_window(id);
                    return;
                }
            } else {
                let mon = &mut monitors[*active_monitor_idx];
                if mon.sticky_is_active() {
                    mon.sticky.move_window(None, x, y, animate);
                    return;
                }
            }
        }

        let workspace = if let Some(id) = id {
            self.workspace_for_window_mut(id)
        } else {
            self.active_workspace_mut()
        };

        let Some(workspace) = workspace else {
            return;
        };
        workspace.move_floating_window(id, x, y, animate);
    }

    pub fn move_view(&mut self, change: PositionChange) {
        let Some(workspace) = self.active_workspace_mut() else {
            return;
        };
        workspace.move_view(change);
    }

    pub fn toggle_workspace_view_focus_mode(&mut self) {
        let Some(workspace) = self.active_workspace_mut() else {
            return;
        };
        workspace.toggle_view_focus_mode();
    }

    pub fn focus_output(&mut self, output: &Output) {
        if let MonitorSet::Normal {
            monitors,
            active_monitor_idx,
            ..
        } = &mut self.monitor_set
        {
            for (idx, mon) in monitors.iter().enumerate() {
                if &mon.output == output {
                    *active_monitor_idx = idx;
                    return;
                }
            }
        }
    }

    pub fn move_to_output(
        &mut self,
        window: Option<&W::Id>,
        output: &Output,
        target_ws_idx: Option<usize>,
        activate: ActivateWindow,
    ) {
        if let Some(InteractiveMoveState::Moving(move_)) = &mut self.interactive_move {
            if window.is_none() || window == Some(move_.tile.window().id()) {
                return;
            }
        }

        if let MonitorSet::Normal {
            monitors,
            active_monitor_idx,
            ..
        } = &mut self.monitor_set
        {
            let mut sticky_window_id = None;
            if window.is_none() && monitors[*active_monitor_idx].sticky_is_active() {
                if let Some(window) = monitors[*active_monitor_idx].sticky.active_window() {
                    sticky_window_id = Some(window.id().clone());
                }
            }
            let window = window.or(sticky_window_id.as_ref());

            let new_idx = monitors
                .iter()
                .position(|mon| &mon.output == output)
                .unwrap();

            if let Some(window) = window {
                if let Some((mon_idx, _)) = monitors
                    .iter()
                    .enumerate()
                    .find(|(_, mon)| mon.sticky_has_window(window))
                {
                    if mon_idx == new_idx {
                        return;
                    }

                    let activate = activate.map_smart(|| {
                        mon_idx == *active_monitor_idx
                            && monitors[mon_idx]
                                .active_window()
                                .is_some_and(|win| win.id() == window)
                    });

                    let Some(mut removed) = monitors[mon_idx].remove_sticky_tile(window) else {
                        return;
                    };
                    removed.tile.stop_move_animations();

                    let view_size = output_size(output);
                    let scale = output.current_scale().fractional_scale();
                    let options = Options::clone(&self.options)
                        .with_merged_layout(monitors[new_idx].layout_config())
                        .adjusted_for_scale(scale);
                    removed
                        .tile
                        .update_config(view_size, scale, Rc::new(options));

                    monitors[new_idx].add_sticky_tile(removed.tile, activate);
                    if activate {
                        *active_monitor_idx = new_idx;
                    }
                    return;
                }
            }

            let (mon_idx, ws_idx) = if let Some(window) = window {
                monitors
                    .iter()
                    .enumerate()
                    .find_map(|(mon_idx, mon)| {
                        mon.workspaces
                            .iter()
                            .position(|ws| ws.has_window(window))
                            .map(|ws_idx| (mon_idx, ws_idx))
                    })
                    .unwrap()
            } else {
                let mon_idx = *active_monitor_idx;
                let mon = &monitors[mon_idx];
                (mon_idx, mon.active_workspace_idx)
            };

            let workspace_idx = target_ws_idx.unwrap_or(monitors[new_idx].active_workspace_idx);
            if mon_idx == new_idx && ws_idx == workspace_idx {
                return;
            }

            let mon = &monitors[new_idx];
            if mon.workspaces.len() <= workspace_idx {
                return;
            }

            let ws_id = mon.workspaces[workspace_idx].id();

            let mon = &mut monitors[mon_idx];
            let activate = activate.map_smart(|| {
                window.is_none_or(|win| {
                    mon_idx == *active_monitor_idx
                        && mon.active_window().map(|win| win.id()) == Some(win)
                })
            });
            let activate = if activate {
                ActivateWindow::Yes
            } else {
                ActivateWindow::No
            };

            let ws = &mut mon.workspaces[ws_idx];
            let Some(window) = window.or_else(|| ws.active_window().map(|win| win.id())) else {
                return;
            };
            let window = window.clone();

            let transaction = Transaction::new();
            let mut removed = ws.remove_tile(&window, transaction);

            removed.tile.stop_move_animations();

            let mon = &mut monitors[new_idx];
            mon.add_tile(
                removed.tile,
                MonitorAddWindowTarget::Workspace {
                    id: ws_id,
                    column_idx: None,
                },
                activate,
                true,
                removed.width,
                removed.is_full_width,
                removed.is_floating,
                None,
            );
            if activate.map_smart(|| false) {
                *active_monitor_idx = new_idx;
            }

            let mon = &mut monitors[mon_idx];
            if mon.workspace_switch.is_none() {
                monitors[mon_idx].clean_up_workspaces();
            }
        }
    }

    pub fn move_column_to_output(
        &mut self,
        output: &Output,
        target_ws_idx: Option<usize>,
        activate: bool,
    ) {
        if let MonitorSet::Normal {
            monitors,
            active_monitor_idx,
            ..
        } = &mut self.monitor_set
        {
            let new_idx = monitors
                .iter()
                .position(|mon| &mon.output == output)
                .unwrap();

            let current = &mut monitors[*active_monitor_idx];
            let sticky_is_active = current.sticky_is_active();
            let ws = current.active_workspace();

            if sticky_is_active || ws.floating_is_active() {
                let activate = if activate {
                    ActivateWindow::Smart
                } else {
                    ActivateWindow::No
                };
                self.move_to_output(None, output, target_ws_idx, activate);
                return;
            }

            let Some(column) = ws.remove_active_column() else {
                return;
            };

            let workspace_idx = target_ws_idx
                .unwrap_or(monitors[new_idx].active_workspace_idx)
                .min(monitors[new_idx].workspaces.len() - 1);
            self.add_column_by_idx(new_idx, workspace_idx, column, activate);
        }
    }

    pub fn move_workspace_to_output(&mut self, output: &Output) -> bool {
        let MonitorSet::Normal {
            monitors,
            active_monitor_idx,
            ..
        } = &self.monitor_set
        else {
            return false;
        };

        let idx = monitors[*active_monitor_idx].active_workspace_idx;
        self.move_workspace_to_output_by_id(idx, None, output)
    }

    // FIXME: accept workspace by id
    pub fn move_workspace_to_output_by_id(
        &mut self,
        old_idx: usize,
        old_output: Option<Output>,
        new_output: &Output,
    ) -> bool {
        let MonitorSet::Normal {
            monitors,
            active_monitor_idx,
            ..
        } = &mut self.monitor_set
        else {
            return false;
        };

        let current_idx = if let Some(old_output) = old_output {
            monitors
                .iter()
                .position(|mon| mon.output == old_output)
                .unwrap()
        } else {
            *active_monitor_idx
        };
        let target_idx = monitors
            .iter()
            .position(|mon| mon.output == *new_output)
            .unwrap();

        let current = &mut monitors[current_idx];

        if current.workspaces.len() <= old_idx {
            return false;
        }

        // Do not do anything if the output is already correct
        if current_idx == target_idx {
            // Just update the original output since this is an explicit movement action.
            current.workspaces[old_idx].original_outputs = vec![OutputId::new(&current.output)];

            return false;
        }

        // Only switch active monitor if the workspace to be moved is the currently focused one on
        // the current monitor.
        let activate =
            current_idx == *active_monitor_idx && old_idx == current.active_workspace_idx;

        let mut ws = current.remove_workspace_by_idx(old_idx);
        ws.original_outputs = vec![OutputId::new(new_output)];

        let target = &mut monitors[target_idx];
        target.insert_workspace(ws, target.active_workspace_idx + 1, activate);

        if activate {
            *active_monitor_idx = target_idx;
        }

        activate
    }

    pub fn set_fullscreen(&mut self, id: &W::Id, is_fullscreen: bool) {
        if !self.applying_linked_mirror_sync {
            if let Some(window) = self.linked_mirror_real_target(id) {
                self.set_fullscreen(&window, is_fullscreen);
                return;
            }
        }

        let sync_root = (!self.applying_linked_mirror_sync)
            .then(|| self.linked_mirror_sync_root_for_window(id))
            .flatten();

        // Check if this is a request to unset the windowed fullscreen state.
        if !is_fullscreen {
            let mut handled = false;
            self.with_windows_mut(|window, _| {
                if window.id() == id && window.is_pending_windowed_fullscreen() {
                    window.request_windowed_fullscreen(false);
                    handled = true;
                }
            });
            if handled {
                if let Some(source) = sync_root {
                    self.sync_linked_mirrors_from_real(&source);
                }
                return;
            }
        }

        if let Some(InteractiveMoveState::Moving(move_)) = &self.interactive_move {
            if move_.tile.window().id() == id {
                return;
            }
        }

        let mut changed = false;
        for ws in self.workspaces_mut() {
            if ws.has_window(id) {
                ws.set_fullscreen(id, is_fullscreen);
                changed = true;
                break;
            }
        }

        if changed {
            if let Some(source) = sync_root {
                self.sync_linked_mirrors_from_real(&source);
            }
        }
    }

    pub fn toggle_fullscreen(&mut self, id: &W::Id) {
        if !self.applying_linked_mirror_sync {
            if let Some(window) = self.linked_mirror_real_target(id) {
                self.toggle_fullscreen(&window);
                return;
            }
        }

        let sync_root = (!self.applying_linked_mirror_sync)
            .then(|| self.linked_mirror_sync_root_for_window(id))
            .flatten();

        if let Some(InteractiveMoveState::Moving(move_)) = &self.interactive_move {
            if move_.tile.window().id() == id {
                return;
            }
        }

        let mut changed = false;
        for ws in self.workspaces_mut() {
            if ws.has_window(id) {
                ws.toggle_fullscreen(id);
                changed = true;
                break;
            }
        }

        if changed {
            if let Some(source) = sync_root {
                self.sync_linked_mirrors_from_real(&source);
            }
        }
    }

    pub fn set_windowed_fullscreen(&mut self, id: &W::Id, fullscreen: bool) {
        let (_, window) = self.windows().find(|(_, win)| win.id() == id).unwrap();

        if window.is_pending_windowed_fullscreen() == fullscreen {
            return;
        }

        if window.pending_sizing_mode().is_fullscreen() {
            // Remove the real fullscreen.
            for ws in self.workspaces_mut() {
                if ws.has_window(id) {
                    ws.set_fullscreen(id, false);
                    break;
                }
            }
        }

        // This will switch is_pending_fullscreen() to false right away.
        self.with_windows_mut(|window, _| {
            if window.id() == id {
                window.request_windowed_fullscreen(fullscreen);
            }
        });
    }

    pub fn toggle_windowed_fullscreen(&mut self, id: &W::Id) {
        if !self.applying_linked_mirror_sync {
            if let Some(window) = self.linked_mirror_real_target(id) {
                self.toggle_windowed_fullscreen(&window);
                return;
            }
        }

        let sync_root = (!self.applying_linked_mirror_sync)
            .then(|| self.linked_mirror_sync_root_for_window(id))
            .flatten();

        let (_, window) = self.windows().find(|(_, win)| win.id() == id).unwrap();
        if window.pending_sizing_mode().is_fullscreen() {
            // Remove the real fullscreen.
            for ws in self.workspaces_mut() {
                if ws.has_window(id) {
                    ws.set_fullscreen(id, false);
                    break;
                }
            }
        }

        // This will switch is_pending_fullscreen() to false right away.
        self.with_windows_mut(|window, _| {
            if window.id() == id {
                window.request_windowed_fullscreen(!window.is_pending_windowed_fullscreen());
            }
        });

        if let Some(source) = sync_root {
            self.sync_linked_mirrors_from_real(&source);
        }
    }

    pub fn set_maximized(&mut self, id: &W::Id, maximize: bool) {
        if !self.applying_linked_mirror_sync {
            if let Some(window) = self.linked_mirror_real_target(id) {
                self.set_maximized(&window, maximize);
                return;
            }
        }

        let sync_root = (!self.applying_linked_mirror_sync)
            .then(|| self.linked_mirror_sync_root_for_window(id))
            .flatten();

        if let Some(InteractiveMoveState::Moving(move_)) = &self.interactive_move {
            if move_.tile.window().id() == id {
                return;
            }
        }

        let mut changed = false;
        for ws in self.workspaces_mut() {
            if ws.has_window(id) {
                ws.set_maximized(id, maximize);
                changed = true;
                break;
            }
        }

        if changed {
            if let Some(source) = sync_root {
                self.sync_linked_mirrors_from_real(&source);
            }
        }
    }

    pub fn toggle_maximized(&mut self, id: &W::Id) {
        if !self.applying_linked_mirror_sync {
            if let Some(window) = self.linked_mirror_real_target(id) {
                self.toggle_maximized(&window);
                return;
            }
        }

        let sync_root = (!self.applying_linked_mirror_sync)
            .then(|| self.linked_mirror_sync_root_for_window(id))
            .flatten();

        if let Some(InteractiveMoveState::Moving(move_)) = &self.interactive_move {
            if move_.tile.window().id() == id {
                return;
            }
        }

        let mut changed = false;
        for ws in self.workspaces_mut() {
            if ws.has_window(id) {
                ws.toggle_maximized(id);
                changed = true;
                break;
            }
        }

        if changed {
            if let Some(source) = sync_root {
                self.sync_linked_mirrors_from_real(&source);
            }
        }
    }

    pub fn workspace_switch_gesture_begin(&mut self, output: &Output, is_touchpad: bool) {
        let monitors = match &mut self.monitor_set {
            MonitorSet::Normal { monitors, .. } => monitors,
            MonitorSet::NoOutputs { .. } => unreachable!(),
        };

        for monitor in monitors {
            // Cancel the gesture on other outputs.
            if &monitor.output != output {
                monitor.workspace_switch_gesture_end(None);
                continue;
            }

            monitor.workspace_switch_gesture_begin(is_touchpad);
        }
    }

    pub fn workspace_switch_gesture_update(
        &mut self,
        delta_y: f64,
        timestamp: Duration,
        is_touchpad: bool,
    ) -> Option<Option<Output>> {
        let monitors = match &mut self.monitor_set {
            MonitorSet::Normal { monitors, .. } => monitors,
            MonitorSet::NoOutputs { .. } => return None,
        };

        for monitor in monitors {
            if let Some(refresh) =
                monitor.workspace_switch_gesture_update(delta_y, timestamp, is_touchpad)
            {
                if refresh {
                    return Some(Some(monitor.output.clone()));
                } else {
                    return Some(None);
                }
            }
        }

        None
    }

    pub fn workspace_switch_gesture_end(&mut self, is_touchpad: Option<bool>) -> Option<Output> {
        let monitors = match &mut self.monitor_set {
            MonitorSet::Normal { monitors, .. } => monitors,
            MonitorSet::NoOutputs { .. } => return None,
        };

        for monitor in monitors {
            if monitor.workspace_switch_gesture_end(is_touchpad) {
                return Some(monitor.output.clone());
            }
        }

        None
    }

    pub fn view_offset_gesture_begin(
        &mut self,
        output: &Output,
        workspace_idx: Option<usize>,
        is_touchpad: bool,
    ) {
        let monitors = match &mut self.monitor_set {
            MonitorSet::Normal { monitors, .. } => monitors,
            MonitorSet::NoOutputs { .. } => unreachable!(),
        };

        for monitor in monitors {
            for (idx, ws) in monitor.workspaces.iter_mut().enumerate() {
                // Cancel the gesture on other workspaces.
                if &monitor.output != output
                    || idx != workspace_idx.unwrap_or(monitor.active_workspace_idx)
                {
                    ws.view_offset_gesture_end(None);
                    continue;
                }

                ws.view_offset_gesture_begin(is_touchpad);
            }
        }
    }

    pub fn pointer_view_offset_gesture_begin(
        &mut self,
        output: &Output,
        workspace_idx: Option<usize>,
    ) {
        let monitors = match &mut self.monitor_set {
            MonitorSet::Normal { monitors, .. } => monitors,
            MonitorSet::NoOutputs { .. } => unreachable!(),
        };

        for monitor in monitors {
            for (idx, ws) in monitor.workspaces.iter_mut().enumerate() {
                if &monitor.output != output
                    || idx != workspace_idx.unwrap_or(monitor.active_workspace_idx)
                {
                    ws.view_offset_gesture_end(None);
                    continue;
                }

                ws.pointer_view_offset_gesture_begin();
            }
        }
    }

    pub fn view_offset_gesture_update(
        &mut self,
        delta_x: f64,
        timestamp: Duration,
        is_touchpad: bool,
    ) -> Option<Option<Output>> {
        let monitors = match &mut self.monitor_set {
            MonitorSet::Normal { monitors, .. } => monitors,
            MonitorSet::NoOutputs { .. } => return None,
        };

        for monitor in monitors {
            let zoom = monitor.overview_zoom();
            let delta_x = delta_x / zoom;

            for ws in &mut monitor.workspaces {
                if let Some(refresh) =
                    ws.view_offset_gesture_update(delta_x, timestamp, is_touchpad)
                {
                    if refresh {
                        return Some(Some(monitor.output.clone()));
                    } else {
                        return Some(None);
                    }
                }
            }
        }

        None
    }

    pub fn view_offset_gesture_end(&mut self, is_touchpad: Option<bool>) -> Option<Output> {
        let monitors = match &mut self.monitor_set {
            MonitorSet::Normal { monitors, .. } => monitors,
            MonitorSet::NoOutputs { .. } => return None,
        };

        for monitor in monitors {
            for ws in &mut monitor.workspaces {
                if ws.view_offset_gesture_end(is_touchpad) {
                    return Some(monitor.output.clone());
                }
            }
        }

        None
    }

    pub fn pointer_view_offset_gesture_update(
        &mut self,
        delta_x: f64,
        timestamp: Duration,
    ) -> Option<Option<Output>> {
        let monitors = match &mut self.monitor_set {
            MonitorSet::Normal { monitors, .. } => monitors,
            MonitorSet::NoOutputs { .. } => return None,
        };

        for monitor in monitors {
            let zoom = monitor.overview_zoom();
            let delta_x = delta_x / zoom;

            for ws in &mut monitor.workspaces {
                if let Some(refresh) = ws.pointer_view_offset_gesture_update(delta_x, timestamp) {
                    if refresh {
                        return Some(Some(monitor.output.clone()));
                    } else {
                        return Some(None);
                    }
                }
            }
        }

        None
    }

    pub fn pointer_view_offset_gesture_end(&mut self) -> Option<Output> {
        let monitors = match &mut self.monitor_set {
            MonitorSet::Normal { monitors, .. } => monitors,
            MonitorSet::NoOutputs { .. } => return None,
        };

        for monitor in monitors {
            for ws in &mut monitor.workspaces {
                if ws.pointer_view_offset_gesture_end() {
                    return Some(monitor.output.clone());
                }
            }
        }

        None
    }

    pub fn overview_gesture_begin(&mut self) {
        self.overview_open = true;

        let value = self.overview_progress.take().map_or(0., |p| p.value());
        let gesture = OverviewGesture {
            tracker: SwipeTracker::new(),
            start: value,
            value,
        };
        self.overview_progress = Some(OverviewProgress::Gesture(gesture));

        self.set_monitors_overview_state();
    }

    pub fn overview_gesture_update(&mut self, delta_y: f64, timestamp: Duration) -> Option<bool> {
        let Some(OverviewProgress::Gesture(gesture)) = &mut self.overview_progress else {
            return None;
        };

        gesture.tracker.push(delta_y, timestamp);

        let total_height = OVERVIEW_GESTURE_MOVEMENT;
        let pos = gesture.tracker.pos() / total_height;
        let new_value = gesture.start + pos;
        let new_value = OVERVIEW_GESTURE_RUBBER_BAND.clamp(0., 1., new_value);

        if gesture.value == new_value {
            return Some(false);
        }

        gesture.value = new_value;
        self.set_monitors_overview_state();

        Some(true)
    }

    pub fn overview_gesture_end(&mut self) -> bool {
        let Some(OverviewProgress::Gesture(gesture)) = &mut self.overview_progress else {
            return false;
        };

        // Take into account any idle time between the last event and now.
        let now = self.clock.now_unadjusted();
        gesture.tracker.push(0., now);

        let total_height = OVERVIEW_GESTURE_MOVEMENT;

        let mut velocity = gesture.tracker.velocity() / total_height;
        let current_pos = gesture.tracker.pos() / total_height;
        let pos = gesture.tracker.projected_end_pos() / total_height;

        let new_value = gesture.start + pos;
        let new_value = new_value.clamp(0., 1.).round();

        velocity *=
            OVERVIEW_GESTURE_RUBBER_BAND.clamp_derivative(0., 1., gesture.start + current_pos);

        self.overview_open = new_value == 1.;
        self.overview_progress = Some(OverviewProgress::Animation(Animation::new(
            self.clock.clone(),
            gesture.value,
            new_value,
            velocity,
            self.options.animations.overview_open_close.0,
        )));

        self.set_monitors_overview_state();

        true
    }

    /// Set the zoom level for the given output, computing the correct focal point
    /// and creating an animation.
    pub fn set_zoom_level(
        &mut self,
        output: &Output,
        target_level: f64,
        cursor_local: Point<f64, Logical>,
        movement_mode: &ZoomMovementMode,
        locked: bool,
    ) {
        let Some(mon) = self.monitor_for_output_mut(output) else {
            return;
        };

        let current_level = mon.zoom_transition.current_level(mon.zoom_state.level);

        let level_changed = (target_level - current_level).abs() >= 0.001;

        let output_size = mon.view_size();

        let target_focal = if locked || target_level <= 1.0 {
            mon.zoom_state.focal
        } else {
            compute_focal_for_cursor(cursor_local, target_level, output_size, movement_mode)
        };

        let current_focal = mon
            .zoom_transition
            .current_focal(current_level, mon.zoom_state.focal);

        let focal_changed = (current_focal.x - target_focal.x).abs() > 0.5
            || (current_focal.y - target_focal.y).abs() > 0.5;

        if !level_changed && !focal_changed {
            return;
        }

        let dynamic_focal_tracking = ZoomLevelGesture::should_use_dynamic_tracking(
            Some(movement_mode),
            locked,
            target_level,
            level_changed,
            true,
            true,
        );

        let focal_anim_config = mon.options.animations.zoom_focal_pan.0;
        let level_anim_config = mon.options.animations.zoom_level_change.0;

        if level_changed {
            let on_edge_cursor_anchor = ZoomLevelGesture::compute_tracking_anchor(
                Some(movement_mode),
                cursor_local,
                output_size,
                current_level,
                current_focal,
            );

            let mut level_anim = ZoomLevelAnimation::new(
                mon.clock.clone(),
                current_level,
                target_level,
                level_anim_config,
            );
            // A locked focal point must stay in place rather than follow the cursor.
            if !locked {
                level_anim = level_anim.with_cursor_tracking(
                    Some(cursor_local),
                    Some(output_size),
                    Some(*movement_mode),
                    on_edge_cursor_anchor,
                );
            }
            mon.zoom_transition.set_level_animation(level_anim);
        }

        if focal_changed && !dynamic_focal_tracking {
            let focal_anim = ZoomFocalAnimation::new(
                mon.clock.clone(),
                current_focal,
                target_focal,
                focal_anim_config,
            );
            mon.zoom_transition.set_focal_animation(Some(focal_anim));
        } else if dynamic_focal_tracking {
            mon.zoom_transition.clear_focal_animation();
        }

        mon.zoom_transition.begin_transition_from_state(
            &mut mon.zoom_state,
            current_level,
            current_focal,
        );
    }

    pub fn zoom_gesture_begin(
        &mut self,
        output: &Output,
        cursor_local: Option<Point<f64, Logical>>,
        output_size: Option<Size<f64, Logical>>,
        movement_mode: Option<ZoomMovementMode>,
    ) {
        let Some(mon) = self.monitor_for_output_mut(output) else {
            return;
        };

        let current_level = mon.zoom_transition.current_level(mon.zoom_state.level);
        let current_focal = mon
            .zoom_transition
            .current_focal(current_level, mon.zoom_state.focal);

        // A locked focal point must stay in place rather than follow the cursor.
        let cursor_local = cursor_local.filter(|_| !mon.zoom_state.locked);

        let on_edge_cursor_anchor = if let (Some(cursor), Some(size)) = (cursor_local, output_size)
        {
            ZoomLevelGesture::compute_tracking_anchor(
                movement_mode.as_ref(),
                cursor,
                size,
                current_level,
                current_focal,
            )
        } else {
            None
        };

        let gesture = ZoomLevelGesture {
            tracker: SwipeTracker::new(),
            start_level: current_level,
            current_level,
            current_focal,
            last_log_scale: None,
            cursor_pos: cursor_local,
            output_size,
            movement_mode,
            on_edge_cursor_anchor,
        };
        mon.zoom_transition.begin_gesture(gesture);

        mon.zoom_transition.mark_transitioning(&mut mon.zoom_state);
    }

    pub fn zoom_gesture_update(
        &mut self,
        output: &Output,
        scale: f64,
        sensitivity: f64,
        timestamp: Duration,
    ) -> Option<bool> {
        let mon = self.monitor_for_output_mut(output)?;

        let gesture = mon.zoom_transition.gesture_mut()?;

        let current_log_scale = scale.ln();
        let log_delta = if let Some(last) = gesture.last_log_scale {
            let delta = (current_log_scale - last) * sensitivity;
            gesture.last_log_scale = Some(current_log_scale);
            delta
        } else {
            gesture.last_log_scale = Some(current_log_scale);
            0.0
        };

        gesture.tracker.push(log_delta, timestamp);

        let log_pos = gesture.tracker.pos();
        let raw_level = log_pos_to_zoom_level(gesture.start_level, log_pos);
        let max_zoom = mon.options.zoom.max_zoom;
        let new_level = clamp_zoom_level_with_rubber_band(raw_level, 1.0, max_zoom);

        if (gesture.current_level - new_level).abs() < 0.0001 {
            return Some(false);
        }

        gesture.current_level = new_level;

        gesture.current_focal = gesture.compute_focal_or(new_level, gesture.current_focal);

        Some(true)
    }

    pub fn zoom_gesture_end(&mut self, output: &Output, cancelled: bool) -> Option<bool> {
        let mon = self.monitor_for_output_mut(output)?;

        let mut gesture = mon.zoom_transition.take_level_gesture()?;

        if cancelled {
            let clear_focal_animation = gesture.start_level > 1.0
                && matches!(
                    gesture.movement_mode.as_ref(),
                    Some(ZoomMovementMode::Centered | ZoomMovementMode::OnEdge)
                );
            let level_anim = ZoomLevelAnimation::new(
                mon.clock.clone(),
                gesture.current_level,
                gesture.start_level,
                mon.options.animations.zoom_level_change.0,
            )
            .with_cursor_tracking(
                gesture.cursor_pos,
                gesture.output_size,
                gesture.movement_mode,
                gesture.on_edge_cursor_anchor,
            );
            mon.zoom_transition
                .cancel_gesture_to_animation(level_anim, clear_focal_animation);

            mon.zoom_transition.begin_transition_from_state(
                &mut mon.zoom_state,
                gesture.current_level,
                gesture.current_focal,
            );
            return Some(true);
        }

        let now = mon.clock.now_unadjusted();
        gesture.tracker.push(0., now);

        let current_log_pos = gesture.tracker.pos();
        let raw_target = log_pos_to_zoom_level(gesture.start_level, current_log_pos);
        let max_zoom = mon.options.zoom.max_zoom;
        let mut target_level = raw_target.clamp(1.0, max_zoom);

        if (target_level - 1.0).abs() < 0.05 {
            target_level = 1.0;
        }

        let level_changed = (target_level - gesture.current_level).abs() >= 0.001;
        let target_focal = gesture.compute_focal_or(target_level, gesture.current_focal);
        let focal_changed = (gesture.current_focal.x - target_focal.x).abs() > 0.5
            || (gesture.current_focal.y - target_focal.y).abs() > 0.5;

        let dynamic_focal_tracking = ZoomLevelGesture::should_use_dynamic_tracking(
            gesture.movement_mode.as_ref(),
            false,
            target_level,
            level_changed,
            gesture.cursor_pos.is_some(),
            gesture.output_size.is_some(),
        );

        let level_anim = if level_changed {
            Some(
                ZoomLevelAnimation::new(
                    mon.clock.clone(),
                    gesture.current_level,
                    target_level,
                    mon.options.animations.zoom_level_change.0,
                )
                .with_cursor_tracking(
                    gesture.cursor_pos,
                    gesture.output_size,
                    gesture.movement_mode,
                    gesture.on_edge_cursor_anchor,
                ),
            )
        } else {
            None
        };

        let focal_anim = if focal_changed && !dynamic_focal_tracking {
            Some(ZoomFocalAnimation::new(
                mon.clock.clone(),
                gesture.current_focal,
                target_focal,
                mon.options.animations.zoom_focal_pan.0,
            ))
        } else {
            None
        };

        mon.zoom_transition.finalize_gesture_to_animation(
            level_anim,
            focal_anim,
            dynamic_focal_tracking,
        );

        mon.zoom_transition.begin_transition_from_state(
            &mut mon.zoom_state,
            gesture.current_level,
            gesture.current_focal,
        );

        Some(true)
    }

    pub fn interactive_move_begin(
        &mut self,
        window_id: W::Id,
        output: &Output,
        start_pos_within_output: Point<f64, Logical>,
    ) -> bool {
        if self.interactive_move.is_some() {
            return false;
        }

        let mut is_sticky = false;
        let (_mon, ws_geo, tile_offset, window_offset, zoom, is_floating) =
            if let Some((mon, ws_geo, tile_offset, window_offset, zoom)) =
                self.monitors().find_map(|mon| {
                    if !mon.sticky_has_window(&window_id) {
                        return None;
                    }
                    if mon.output() != output {
                        return None;
                    }

                    let zoom = mon.overview_zoom();
                    let ws_geo = mon.sticky_render_geo(start_pos_within_output);
                    let (tile, tile_offset) = mon
                        .sticky
                        .tiles_with_render_positions()
                        .find(|(tile, _)| tile.window().id() == &window_id)?;
                    let window_offset = tile.window_loc();

                    Some((mon, ws_geo, tile_offset, window_offset, zoom))
                })
            {
                is_sticky = true;
                (mon, ws_geo, tile_offset, window_offset, zoom, true)
            } else {
                let Some((mon, (ws, ws_geo))) = self.monitors().find_map(|mon| {
                    mon.workspaces_with_render_geo()
                        .find(|(ws, _)| ws.has_window(&window_id))
                        .map(|rv| (mon, rv))
                }) else {
                    return false;
                };

                if mon.output() != output {
                    return false;
                }

                let zoom = mon.overview_zoom();
                let is_floating = ws.is_floating(&window_id);
                let (tile, tile_offset, _visible) = ws
                    .tiles_with_render_positions()
                    .find(|(tile, _, _)| tile.window().id() == &window_id)
                    .unwrap();
                let window_offset = tile.window_loc();

                (mon, ws_geo, tile_offset, window_offset, zoom, is_floating)
            };

        let tile_pos = ws_geo.loc + tile_offset.upscale(zoom);

        let pointer_offset_within_window =
            start_pos_within_output - tile_pos - window_offset.upscale(zoom);
        let window_size = if is_sticky {
            self.monitor_for_output(output)
                .and_then(|mon| {
                    mon.sticky
                        .tiles()
                        .find(|tile| tile.window().id() == &window_id)
                        .map(|tile| tile.window_size())
                })
                .unwrap()
                .upscale(zoom)
        } else {
            self.monitors()
                .find_map(|mon| {
                    mon.workspaces_with_render_geo()
                        .find(|(ws, _)| ws.has_window(&window_id))
                        .and_then(|(ws, _)| {
                            ws.tiles()
                                .find(|tile| tile.window().id() == &window_id)
                                .map(|tile| tile.window_size())
                        })
                })
                .unwrap()
                .upscale(zoom)
        };
        let pointer_ratio_within_window = (
            f64::clamp(pointer_offset_within_window.x / window_size.w, 0., 1.),
            f64::clamp(pointer_offset_within_window.y / window_size.h, 0., 1.),
        );

        self.interactive_move = Some(InteractiveMoveState::Starting {
            window_id,
            pointer_delta: Point::from((0., 0.)),
            pointer_ratio_within_window,
        });

        for mon in self.monitors_mut() {
            mon.dnd_scroll_gesture_begin();
        }

        // Lock the view for scrolling interactive move.
        if !is_floating {
            for ws in self.workspaces_mut() {
                ws.dnd_scroll_gesture_begin();
            }
        }

        true
    }

    pub fn interactive_move_update(
        &mut self,
        window: &W::Id,
        delta: Point<f64, Logical>,
        output: Output,
        pointer_pos_within_output: Point<f64, Logical>,
        snap_enabled: bool,
    ) -> bool {
        let hint_output = output.clone();
        let Some(state) = self.interactive_move.take() else {
            return false;
        };

        match state {
            InteractiveMoveState::Starting {
                window_id,
                mut pointer_delta,
                pointer_ratio_within_window,
            } => {
                if window_id != *window {
                    self.interactive_move = Some(InteractiveMoveState::Starting {
                        window_id,
                        pointer_delta,
                        pointer_ratio_within_window,
                    });
                    return false;
                }

                let overview_zoom = self
                    .monitor_for_output(&output)
                    .map_or_else(|| self.overview_zoom(), Monitor::overview_zoom);
                let delta = delta.downscale(overview_zoom);

                pointer_delta += delta;

                let (cx, cy) = (pointer_delta.x, pointer_delta.y);
                let sq_dist = cx * cx + cy * cy;

                let factor = RubberBand {
                    stiffness: 1.0,
                    limit: 0.5,
                }
                .band(sq_dist / INTERACTIVE_MOVE_START_THRESHOLD);

                let mut is_sticky = false;
                let sticky_mon_idx = self
                    .monitors()
                    .position(|mon| mon.sticky_has_window(&window_id));
                let (is_floating, tile, workspace_config) = if let Some(mon_idx) = sticky_mon_idx {
                    is_sticky = true;
                    let mon = self.monitors_mut().nth(mon_idx).unwrap();
                    let tile = mon
                        .sticky
                        .tiles_mut()
                        .find(|tile| *tile.window().id() == window_id)
                        .unwrap();
                    (true, tile, None)
                } else {
                    self.workspaces_mut()
                        .find(|ws| ws.has_window(&window_id))
                        .map(|ws| {
                            let workspace_config =
                                ws.layout_config().cloned().map(|c| (ws.id(), c));
                            (
                                ws.is_floating(&window_id),
                                ws.tiles_mut()
                                    .find(|tile| *tile.window().id() == window_id)
                                    .unwrap(),
                                workspace_config,
                            )
                        })
                        .unwrap()
                };
                tile.interactive_move_offset = pointer_delta.upscale(factor);

                // Put it back to be able to easily return.
                self.interactive_move = Some(InteractiveMoveState::Starting {
                    window_id: window_id.clone(),
                    pointer_delta,
                    pointer_ratio_within_window,
                });

                if !is_floating && sq_dist < INTERACTIVE_MOVE_START_THRESHOLD {
                    return true;
                }

                let output_config = self
                    .monitors()
                    .find(|mon| mon.output() == &output)
                    .and_then(|mon| mon.layout_config().cloned());

                // If the pointer is currently on the window's own output, then we can animate the
                // window movement from its current (rubberbanded and possibly moved away) position
                // to the pointer. Otherwise, we just teleport it as the layout code is not aware
                // of monitor positions.
                //
                // FIXME: when and if the layout code knows about monitor positions, this will be
                // potentially animatable.
                let mut tile_pos = None;
                if let Some(mon) = self.monitor_for_output(&output) {
                    if is_sticky {
                        let zoom = mon.overview_zoom();
                        if let Some((_, tile_offset)) = mon
                            .sticky
                            .tiles_with_render_positions()
                            .find(|(tile, _)| tile.window().id() == window)
                        {
                            let ws_geo = mon.sticky_render_geo(pointer_pos_within_output);
                            tile_pos = Some((ws_geo.loc + tile_offset.upscale(zoom), zoom));
                        }
                    } else if let Some((ws, ws_geo)) = mon
                        .workspaces_with_render_geo()
                        .find(|(ws, _)| ws.has_window(window))
                    {
                        let (_, tile_offset, _) = ws
                            .tiles_with_render_positions()
                            .find(|(tile, _, _)| tile.window().id() == window)
                            .unwrap();

                        let overview_zoom = mon.overview_zoom();
                        tile_pos = Some((
                            ws_geo.loc + tile_offset.upscale(overview_zoom),
                            overview_zoom,
                        ));
                    }
                }

                // Clear it before calling remove_window() to avoid running interactive_move_end()
                // in the middle of interactive_move_update() and the confusion that causes.
                self.interactive_move = None;

                // Unset fullscreen before removing the tile. This will restore its size properly,
                // and move it to floating if needed, so we don't have to deal with that here.
                if !is_sticky {
                    if let Some(ws) = self.workspace_for_window_mut(&window_id) {
                        ws.set_fullscreen(window, false);
                        ws.set_maximized(window, false);
                    }
                }

                let RemovedTile {
                    mut tile,
                    width,
                    height,
                    is_full_width,
                    is_floating,
                    is_sticky,
                } = self.remove_window(window, Transaction::new()).unwrap();

                tile.stop_move_animations();
                tile.interactive_move_offset = Point::from((0., 0.));
                tile.window().output_enter(&output);
                tile.window().set_preferred_scale_transform(
                    output.current_scale(),
                    output.current_transform(),
                );

                let view_size = output_size(&output);
                let scale = output.current_scale().fractional_scale();
                let options = Options::clone(&self.options)
                    .with_merged_layout(output_config.as_ref())
                    .with_merged_layout(workspace_config.as_ref().map(|(_, c)| c))
                    .adjusted_for_scale(scale);
                tile.update_config(view_size, scale, Rc::new(options));

                if is_floating {
                    // Unlock the view in case we locked it moving a fullscreen window that is
                    // going to unfullscreen to floating.
                    for ws in self.workspaces_mut() {
                        ws.dnd_scroll_gesture_end();
                    }
                } else {
                    // Animate to semitransparent.
                    tile.animate_alpha(
                        1.,
                        INTERACTIVE_MOVE_ALPHA,
                        self.options.animations.window_movement.0,
                    );
                    tile.hold_alpha_animation_after_done();
                }

                let mut data = InteractiveMoveData {
                    tile,
                    output,
                    pointer_pos_within_output,
                    width,
                    height,
                    is_full_width,
                    is_floating,
                    is_sticky,
                    pointer_ratio_within_window,
                    output_config,
                    workspace_config,
                    snap_enabled,
                    floating_hint: None,
                };

                if let Some((tile_pos, overview_zoom)) = tile_pos {
                    let new_tile_pos = data.tile_render_location(overview_zoom);
                    data.tile
                        .animate_move_from((tile_pos - new_tile_pos).downscale(overview_zoom));
                }

                self.interactive_move = Some(InteractiveMoveState::Moving(data));
            }
            InteractiveMoveState::Moving(mut move_) => {
                if window != move_.tile.window().id() {
                    self.interactive_move = Some(InteractiveMoveState::Moving(move_));
                    return false;
                }

                let mut update_config = false;
                if !move_.is_sticky {
                    let mut ws_id = None;
                    if let Some(mon) = self.monitor_for_output(&output) {
                        let (insert_ws, _) = mon.insert_position(move_.pointer_pos_within_output);
                        if let InsertWorkspace::Existing(id) = insert_ws {
                            ws_id = Some(id);
                        }
                    }

                    // If moved over a different workspace, reset the config override.
                    if let Some((id, _)) = &move_.workspace_config {
                        if Some(*id) != ws_id {
                            move_.workspace_config = None;
                            update_config = true;
                        }
                    }
                }

                if output != move_.output {
                    move_.tile.window().output_leave(&move_.output);
                    move_.tile.window().output_enter(&output);
                    move_.tile.window().set_preferred_scale_transform(
                        output.current_scale(),
                        output.current_transform(),
                    );
                    move_.output = output.clone();
                    self.focus_output(&output);

                    move_.output_config = self
                        .monitor_for_output(&output)
                        .and_then(|mon| mon.layout_config().cloned());

                    update_config = true;
                }

                if update_config {
                    let view_size = output_size(&output);
                    let scale = output.current_scale().fractional_scale();
                    let options = Options::clone(&self.options)
                        .with_merged_layout(move_.output_config.as_ref())
                        .with_merged_layout(move_.workspace_config.as_ref().map(|(_, c)| c))
                        .adjusted_for_scale(scale);
                    move_.tile.update_config(view_size, scale, Rc::new(options));
                }

                move_.pointer_pos_within_output = pointer_pos_within_output;
                move_.snap_enabled = snap_enabled;

                self.interactive_move = Some(InteractiveMoveState::Moving(move_));
            }
        }

        self.refresh_interactive_move_hint(Some(&hint_output));

        true
    }

    pub fn interactive_move_end(&mut self, window: &W::Id) {
        let was_moving = self.targets_interactively_moved_window(Some(window));
        self.interactive_move_end_inner(window);
        if was_moving {
            self.sync_linked_mirrors_after_interactive_move(window);
        }
    }

    fn interactive_move_end_inner(&mut self, window: &W::Id) {
        if matches!(self.interactive_move, Some(InteractiveMoveState::Moving(_))) {
            self.refresh_interactive_move_hint(None);
        }

        let Some(move_) = &self.interactive_move else {
            return;
        };

        let move_ = match move_ {
            InteractiveMoveState::Starting { window_id, .. } => {
                if window_id != window {
                    return;
                }

                let Some(InteractiveMoveState::Starting { window_id, .. }) =
                    self.interactive_move.take()
                else {
                    unreachable!()
                };

                for mon in self.monitors_mut() {
                    mon.dnd_scroll_gesture_end();
                }

                for ws in self.workspaces_mut() {
                    if let Some(tile) = ws.tiles_mut().find(|tile| *tile.window().id() == window_id)
                    {
                        let offset = tile.interactive_move_offset;
                        tile.interactive_move_offset = Point::from((0., 0.));
                        tile.animate_move_from(offset);
                    }

                    // Unlock the view on the workspaces, but if the moved window was active,
                    // preserve that.
                    let moved_tile_was_active =
                        ws.active_window().is_some_and(|win| *win.id() == window_id);

                    ws.dnd_scroll_gesture_end();

                    if moved_tile_was_active {
                        ws.activate_window(&window_id);
                    }
                }

                for mon in self.monitors_mut() {
                    let moved_tile_was_active = mon
                        .sticky
                        .active_window()
                        .is_some_and(|win| *win.id() == window_id);
                    if let Some(tile) = mon
                        .sticky
                        .tiles_mut()
                        .find(|tile| *tile.window().id() == window_id)
                    {
                        let offset = tile.interactive_move_offset;
                        tile.interactive_move_offset = Point::from((0., 0.));
                        tile.animate_move_from(offset);
                    }

                    if moved_tile_was_active {
                        mon.activate_sticky_window(&window_id);
                    }
                }

                return;
            }
            InteractiveMoveState::Moving(move_) => move_,
        };

        if window != move_.tile.window().id() {
            return;
        }

        let Some(InteractiveMoveState::Moving(mut move_)) = self.interactive_move.take() else {
            unreachable!()
        };

        for mon in self.monitors_mut() {
            mon.dnd_scroll_gesture_end();
        }

        // Unlock the view on the workspaces.
        if !move_.is_floating {
            for ws in self.workspaces_mut() {
                ws.dnd_scroll_gesture_end();
            }

            // Also animate the tile back to opaque.
            move_.tile.animate_alpha(
                INTERACTIVE_MOVE_ALPHA,
                1.,
                self.options.animations.window_movement.0,
            );
        }

        // Dragging in the overview shouldn't switch the workspace and so on.
        let allow_to_activate_workspace = !self.overview_open;

        match &mut self.monitor_set {
            MonitorSet::Normal {
                monitors,
                active_monitor_idx,
                ..
            } => {
                if move_.is_sticky {
                    let (mon, zoom) = if let Some(mon) =
                        monitors.iter_mut().find(|mon| mon.output == move_.output)
                    {
                        let zoom = mon.overview_zoom();
                        (mon, zoom)
                    } else {
                        let mon = &mut monitors[*active_monitor_idx];
                        let zoom = mon.overview_zoom();
                        (mon, zoom)
                    };

                    let ws_geo = if self.overview_progress.is_some() {
                        let (insert_ws, geo) = mon.insert_position(move_.pointer_pos_within_output);
                        Self::project_insert_workspace_render_geo(mon, insert_ws, geo)
                            .unwrap_or_else(|| Rectangle::from_size(mon.view_size()))
                    } else {
                        // Outside the overview, sticky windows are at the monitor origin.
                        Rectangle::from_size(mon.view_size())
                    };

                    let tile_render_loc = move_.tile_render_location(zoom);
                    let mut tile = move_.tile;

                    let pos = (tile_render_loc - ws_geo.loc).downscale(zoom);
                    tile.floating_pos = Some(mon.sticky.logical_to_size_frac(pos));

                    if let Some(size) = tile.window().expected_size() {
                        tile.floating_window_size = Some(size);
                    }

                    let win_id = tile.window().id().clone();
                    mon.add_sticky_tile(tile, true);

                    if let Some((tile, tile_offset)) = mon
                        .sticky
                        .tiles_with_render_positions_mut(false)
                        .find(|(tile, _)| tile.window().id() == &win_id)
                    {
                        let new_tile_render_loc = ws_geo.loc + tile_offset.upscale(zoom);
                        tile.animate_move_from(
                            (tile_render_loc - new_tile_render_loc).downscale(zoom),
                        );
                    }

                    return;
                }

                let (mon, insert_ws, position, workspace_geo, zoom) =
                    if let Some(mon) = monitors.iter_mut().find(|mon| mon.output == move_.output) {
                        let overview_zoom = mon.overview_zoom();

                        let (insert_ws, geo) = mon.insert_position(move_.pointer_pos_within_output);
                        let workspace_geo =
                            Self::project_insert_workspace_render_geo(mon, insert_ws, geo);
                        let position = match insert_ws {
                            InsertWorkspace::Existing(ws_id) => {
                                let ws_idx = mon.idx_of_ws(ws_id).unwrap();

                                let position = if move_.is_floating {
                                    InsertPosition::Floating
                                } else {
                                    let pos_within_workspace = (move_.pointer_pos_within_output
                                        - geo.loc)
                                        .downscale(overview_zoom);
                                    let ws = &mut mon.workspaces[ws_idx];
                                    ws.scrolling_insert_position(pos_within_workspace)
                                };
                                position
                            }
                            InsertWorkspace::NewAt(_) => {
                                if move_.is_floating {
                                    InsertPosition::Floating
                                } else {
                                    InsertPosition::NewColumn(0)
                                }
                            }
                        };

                        (mon, insert_ws, position, workspace_geo, overview_zoom)
                    } else {
                        let mon = &mut monitors[*active_monitor_idx];
                        let overview_zoom = mon.overview_zoom();
                        // No point in trying to use the pointer position on the wrong output.
                        let ws = &mon.workspaces[0];
                        let ws_geo = mon.workspaces_render_geo().next().unwrap();

                        let position = if move_.is_floating {
                            InsertPosition::Floating
                        } else {
                            ws.scrolling_insert_position(Point::from((0., 0.)))
                        };

                        let insert_ws = InsertWorkspace::Existing(ws.id());
                        (mon, insert_ws, position, Some(ws_geo), overview_zoom)
                    };

                let win_id = move_.tile.window().id().clone();
                let tile_render_loc = move_.tile_render_location(zoom);

                let ws_idx = match insert_ws {
                    InsertWorkspace::Existing(ws_id) => mon.idx_of_ws(ws_id).unwrap(),
                    InsertWorkspace::NewAt(ws_idx) => mon.add_or_reuse_empty_workspace_at(ws_idx),
                };

                match position {
                    InsertPosition::NewColumn(column_idx) => {
                        let ws_id = mon.workspaces[ws_idx].id();
                        mon.add_tile(
                            move_.tile,
                            MonitorAddWindowTarget::Workspace {
                                id: ws_id,
                                column_idx: Some(column_idx),
                            },
                            ActivateWindow::Yes,
                            allow_to_activate_workspace,
                            move_.width,
                            move_.is_full_width,
                            false,
                            None,
                        );
                    }
                    InsertPosition::InColumn(column_idx, tile_idx) => {
                        mon.add_tile_to_column(
                            ws_idx,
                            column_idx,
                            Some(tile_idx),
                            move_.tile,
                            true,
                            allow_to_activate_workspace,
                        );
                    }
                    InsertPosition::Floating => {
                        let mut tile = move_.tile;
                        tile.floating_pos = None;

                        if let Some(geo) = workspace_geo {
                            let pos = (tile_render_loc - geo.loc).downscale(zoom);
                            let pos = mon.workspaces[ws_idx].floating_logical_to_size_frac(pos);
                            tile.floating_pos = Some(pos);
                        } else {
                            error!(
                                "workspace geo unset for inserting a floating tile \
                                 during interactive move"
                            );
                        }

                        // Set the floating size so it takes into account any window resizing that
                        // took place during the move.
                        if let Some(size) = tile.window().expected_size() {
                            tile.floating_window_size = Some(size);
                        }

                        let ws_id = mon.workspaces[ws_idx].id();
                        mon.add_tile(
                            tile,
                            MonitorAddWindowTarget::Workspace {
                                id: ws_id,
                                column_idx: None,
                            },
                            ActivateWindow::Yes,
                            allow_to_activate_workspace,
                            move_.width,
                            move_.is_full_width,
                            true,
                            None,
                        );
                    }
                }

                // needed because empty_workspace_above_first could have modified the idx
                let (tile, tile_offset, ws_geo) = mon
                    .workspaces_with_render_geo_mut(false)
                    .find_map(|(ws, geo)| {
                        ws.tiles_with_render_positions_mut(false)
                            .find(|(tile, _)| tile.window().id() == &win_id)
                            .map(|(tile, tile_offset)| (tile, tile_offset, geo))
                    })
                    .unwrap();
                let new_tile_render_loc = ws_geo.loc + tile_offset.upscale(zoom);

                tile.animate_move_from((tile_render_loc - new_tile_render_loc).downscale(zoom));

                // Interactive move into floating barely animates (it doesn't really move after
                // being dropped), so setting it as moving between workspaces would just cause it to
                // awkwardly sit unclipped for a moment before the animation runs out.
                if !matches!(position, InsertPosition::Floating) {
                    tile.set_anim_y_between_workspaces();
                }
            }
            MonitorSet::NoOutputs { workspaces, .. } => {
                if workspaces.is_empty() {
                    workspaces.push(Workspace::new_no_outputs(
                        self.clock.clone(),
                        self.options.clone(),
                    ));
                }
                let ws = &mut workspaces[0];

                // No point in trying to use the pointer position without outputs.
                ws.add_tile(
                    move_.tile,
                    WorkspaceAddWindowTarget::Auto,
                    ActivateWindow::Yes,
                    move_.width,
                    move_.is_full_width,
                    move_.is_floating,
                    None,
                );
            }
        }
    }

    pub fn interactive_move_is_moving_above_output(&self, output: &Output) -> bool {
        let Some(InteractiveMoveState::Moving(move_)) = &self.interactive_move else {
            return false;
        };

        move_.output == *output
    }

    pub fn interactive_move_is_moving(&self) -> bool {
        matches!(
            &self.interactive_move,
            Some(InteractiveMoveState::Moving(_))
        )
    }

    pub fn dnd_update(&mut self, output: Output, pointer_pos_within_output: Point<f64, Logical>) {
        let begin_gesture = self.dnd.is_none();

        self.dnd = Some(DndData {
            output,
            pointer_pos_within_output,
            hold: None,
        });

        if begin_gesture {
            for mon in self.monitors_mut() {
                mon.dnd_scroll_gesture_begin();
            }

            for ws in self.workspaces_mut() {
                ws.dnd_scroll_gesture_begin();
            }
        }
    }

    pub fn dnd_end(&mut self) {
        if self.dnd.is_none() {
            return;
        }

        self.dnd = None;

        for mon in self.monitors_mut() {
            mon.dnd_scroll_gesture_end();
        }

        for ws in self.workspaces_mut() {
            ws.dnd_scroll_gesture_end();
        }
    }

    pub fn interactive_resize_begin(&mut self, window: W::Id, edges: ResizeEdge) -> bool {
        if !self.applying_linked_mirror_sync {
            if let Some(real) = self.linked_mirror_real_target(&window) {
                return self.interactive_resize_begin(real, edges);
            }
        }

        match &mut self.monitor_set {
            MonitorSet::Normal { monitors, .. } => {
                for mon in monitors {
                    if mon.sticky.has_window(&window) {
                        return mon.sticky.interactive_resize_begin(window.clone(), edges);
                    }

                    for ws in &mut mon.workspaces {
                        if ws.has_window(&window) {
                            return ws.interactive_resize_begin(window, edges);
                        }
                    }
                }
            }
            MonitorSet::NoOutputs { workspaces, .. } => {
                for ws in workspaces {
                    if ws.has_window(&window) {
                        return ws.interactive_resize_begin(window, edges);
                    }
                }
            }
        }

        false
    }

    pub fn interactive_resize_update(
        &mut self,
        window: &W::Id,
        delta: Point<f64, Logical>,
    ) -> bool {
        if !self.applying_linked_mirror_sync {
            if let Some(real) = self.linked_mirror_real_target(window) {
                return self.interactive_resize_update(&real, delta);
            }
        }

        let sync_root = (!self.applying_linked_mirror_sync)
            .then(|| self.linked_mirror_sync_root_for_window(window))
            .flatten();

        if let Some(InteractiveMoveState::Moving(move_)) = &self.interactive_move {
            if move_.tile.window().id() == window {
                return false;
            }
        }

        match &mut self.monitor_set {
            MonitorSet::Normal { monitors, .. } => {
                for mon in monitors {
                    if mon.sticky.has_window(window) {
                        let updated = mon.sticky.interactive_resize_update(window, delta);
                        if updated {
                            if let Some(source) = sync_root {
                                self.sync_linked_mirrors_from_real(&source);
                            }
                        }
                        return updated;
                    }

                    for ws in &mut mon.workspaces {
                        if ws.has_window(window) {
                            let updated = ws.interactive_resize_update(window, delta);
                            if updated {
                                if let Some(source) = sync_root {
                                    self.sync_linked_mirrors_from_real(&source);
                                }
                            }
                            return updated;
                        }
                    }
                }
            }
            MonitorSet::NoOutputs { workspaces, .. } => {
                for ws in workspaces {
                    if ws.has_window(window) {
                        let updated = ws.interactive_resize_update(window, delta);
                        if updated {
                            if let Some(source) = sync_root {
                                self.sync_linked_mirrors_from_real(&source);
                            }
                        }
                        return updated;
                    }
                }
            }
        }

        false
    }

    pub fn interactive_resize_end(&mut self, window: &W::Id) {
        if !self.applying_linked_mirror_sync {
            if let Some(real) = self.linked_mirror_real_target(window) {
                self.interactive_resize_end(&real);
                return;
            }
        }

        let sync_root = (!self.applying_linked_mirror_sync)
            .then(|| self.linked_mirror_sync_root_for_window(window))
            .flatten();

        if let Some(InteractiveMoveState::Moving(move_)) = &self.interactive_move {
            if move_.tile.window().id() == window {
                return;
            }
        }

        match &mut self.monitor_set {
            MonitorSet::Normal { monitors, .. } => {
                for mon in monitors {
                    if mon.sticky.has_window(window) {
                        mon.sticky.interactive_resize_end(Some(window));
                        if let Some(source) = sync_root {
                            self.sync_linked_mirrors_from_real(&source);
                        }
                        return;
                    }

                    for ws in &mut mon.workspaces {
                        if ws.has_window(window) {
                            ws.interactive_resize_end(Some(window));
                            if let Some(source) = sync_root {
                                self.sync_linked_mirrors_from_real(&source);
                            }
                            return;
                        }
                    }
                }
            }
            MonitorSet::NoOutputs { workspaces, .. } => {
                for ws in workspaces {
                    if ws.has_window(window) {
                        ws.interactive_resize_end(Some(window));
                        if let Some(source) = sync_root {
                            self.sync_linked_mirrors_from_real(&source);
                        }
                        return;
                    }
                }
            }
        }
    }

    pub fn move_workspace_down(&mut self) {
        let Some(monitor) = self.active_monitor() else {
            return;
        };
        monitor.move_workspace_down();
    }

    pub fn move_workspace_up(&mut self) {
        let Some(monitor) = self.active_monitor() else {
            return;
        };
        monitor.move_workspace_up();
    }

    pub fn move_workspace_to_idx(
        &mut self,
        reference: Option<(Option<Output>, usize)>,
        new_idx: usize,
    ) {
        let (monitor, old_idx) = if let Some((output, old_idx)) = reference {
            let monitor = if let Some(output) = output {
                let Some(monitor) = self.monitor_for_output_mut(&output) else {
                    return;
                };
                monitor
            } else {
                // In case a numbered workspace reference is used, assume the active monitor
                let Some(monitor) = self.active_monitor() else {
                    return;
                };
                monitor
            };

            (monitor, old_idx)
        } else {
            let Some(monitor) = self.active_monitor() else {
                return;
            };
            let index = monitor.active_workspace_idx;
            (monitor, index)
        };

        monitor.move_workspace_to_idx(old_idx, new_idx);
    }

    pub fn set_workspace_name(&mut self, name: String, reference: Option<WorkspaceReference>) {
        // ignore the request if the name is already used by another workspace
        if self.find_workspace_by_name(&name).is_some() {
            return;
        }

        let ws = if let Some(reference) = reference {
            self.find_workspace_by_ref(reference)
        } else {
            self.active_workspace_mut_keep_focus()
        };
        let Some(ws) = ws else {
            return;
        };

        ws.name.replace(name);

        let wsid = ws.id();

        // if `empty_workspace_above_first` is set and `ws` is the first
        // workspace on a monitor, another empty workspace needs to
        // be added before.
        // Conversely, if `ws` was the last workspace on a monitor, an
        // empty workspace needs to be added after.

        if let MonitorSet::Normal {
            monitors,
            active_monitor_idx,
            ..
        } = &mut self.monitor_set
        {
            let monitor = &mut monitors[*active_monitor_idx];
            if monitor.options.layout.empty_workspace_above_first
                && monitor
                    .workspaces
                    .first()
                    .is_some_and(|first| first.id() == wsid)
            {
                monitor.add_workspace_top();
            }
            if monitor
                .workspaces
                .last()
                .is_some_and(|last| last.id() == wsid)
            {
                monitor.add_workspace_bottom();
            }
        }
    }

    pub fn unset_workspace_name(&mut self, reference: Option<WorkspaceReference>) {
        let ws = if let Some(reference) = reference {
            self.find_workspace_by_ref(reference)
        } else {
            self.active_workspace_mut_keep_focus()
        };
        let Some(ws) = ws else {
            return;
        };
        let id = ws.id();

        self.unname_workspace_by_id(id);
    }

    pub fn set_monitors_overview_state(&mut self) {
        let MonitorSet::Normal { monitors, .. } = &mut self.monitor_set else {
            return;
        };

        for mon in monitors {
            mon.overview_open = self.overview_open;
            mon.set_overview_progress(self.overview_progress.as_ref());
        }
    }

    pub fn toggle_overview(&mut self) {
        self.overview_open = !self.overview_open;

        let from = self.overview_progress.take().map_or(0., |p| p.value());
        let to = if self.overview_open { 1. } else { 0. };

        self.overview_progress = Some(OverviewProgress::Animation(Animation::new(
            self.clock.clone(),
            from,
            to,
            0.,
            self.options.animations.overview_open_close.0,
        )));

        self.set_monitors_overview_state();
    }

    pub fn open_overview(&mut self) -> bool {
        if self.overview_open {
            return false;
        }

        self.toggle_overview();
        true
    }

    pub fn close_overview(&mut self) -> bool {
        if !self.overview_open {
            return false;
        }

        self.toggle_overview();
        true
    }

    pub fn toggle_overview_to_workspace(&mut self, ws_idx: usize) {
        let config = self.options.animations.overview_open_close.0;
        if let Some(mon) = self.active_monitor() {
            mon.activate_workspace_with_anim_config(ws_idx, Some(config));
        }
        self.toggle_overview();
    }

    pub fn start_open_animation_for_window(&mut self, window: &W::Id) {
        if let Some(InteractiveMoveState::Moving(move_)) = &self.interactive_move {
            if move_.tile.window().id() == window {
                return;
            }
        }

        if let MonitorSet::Normal { monitors, .. } = &mut self.monitor_set {
            for mon in monitors {
                if mon.sticky.start_open_animation(window) {
                    return;
                }
            }
        }

        for ws in self.workspaces_mut() {
            if ws.start_open_animation(window) {
                return;
            }
        }
    }

    pub fn store_unmap_snapshot(
        &mut self,
        renderer: &mut GlesRenderer,
        xray: Option<&mut Xray>,
        xray_has_blocked_out_layers: bool,
        window: &W::Id,
    ) {
        let _span = tracy_client::span!("Layout::store_unmap_snapshot");

        let overview_zoom = match &self.interactive_move {
            Some(InteractiveMoveState::Moving(move_)) if move_.tile.window().id() == window => self
                .monitor_for_output(&move_.output)
                .map_or_else(|| self.overview_zoom(), Monitor::overview_zoom),
            _ => self.overview_zoom(),
        };

        if let Some(InteractiveMoveState::Moving(move_)) = &mut self.interactive_move {
            if move_.tile.window().id() == window {
                let pos_within_output = move_.tile_render_location(overview_zoom);

                // Computation matches update_render_elements().
                let view_rect =
                    Rectangle::new(pos_within_output.upscale(-1.), output_size(&move_.output))
                        .downscale(overview_zoom);
                move_.tile.update_render_elements(false, view_rect);

                move_.tile.store_unmap_snapshot_if_empty(
                    renderer,
                    xray,
                    xray_has_blocked_out_layers,
                    XrayPos::new(pos_within_output, overview_zoom),
                );
                return;
            }
        }

        match &mut self.monitor_set {
            MonitorSet::Normal { monitors, .. } => {
                for mon in monitors {
                    let zoom = mon.overview_zoom();

                    if mon.sticky.has_window(window) {
                        let geo = mon
                            .workspaces_render_geo()
                            .nth(mon.active_workspace_idx())
                            .unwrap_or_else(|| Rectangle::from_size(mon.view_size()));
                        mon.sticky.store_unmap_snapshot_if_empty(
                            renderer,
                            xray,
                            xray_has_blocked_out_layers,
                            XrayPos::new(geo.loc, zoom),
                            window,
                        );
                        return;
                    }

                    for (ws, geo) in mon.workspaces_with_render_geo_mut(false) {
                        if ws.has_window(window) {
                            ws.store_unmap_snapshot_if_empty(
                                renderer,
                                xray,
                                xray_has_blocked_out_layers,
                                XrayPos::new(geo.loc, zoom),
                                window,
                            );
                            return;
                        }
                    }
                }
            }
            MonitorSet::NoOutputs { workspaces, .. } => {
                for ws in workspaces {
                    if ws.has_window(window) {
                        ws.store_unmap_snapshot_if_empty(
                            renderer,
                            xray,
                            xray_has_blocked_out_layers,
                            XrayPos::default(),
                            window,
                        );
                        return;
                    }
                }
            }
        }
    }

    pub fn clear_unmap_snapshot(&mut self, window: &W::Id) {
        if let Some(InteractiveMoveState::Moving(move_)) = &mut self.interactive_move {
            if move_.tile.window().id() == window {
                let _ = move_.tile.take_unmap_snapshot();
                return;
            }
        }

        match &mut self.monitor_set {
            MonitorSet::Normal { monitors, .. } => {
                for mon in monitors {
                    if mon.sticky.has_window(window) {
                        mon.sticky.clear_unmap_snapshot(window);
                        return;
                    }

                    for ws in &mut mon.workspaces {
                        if ws.has_window(window) {
                            ws.clear_unmap_snapshot(window);
                            return;
                        }
                    }
                }
            }
            MonitorSet::NoOutputs { workspaces, .. } => {
                for ws in workspaces {
                    if ws.has_window(window) {
                        ws.clear_unmap_snapshot(window);
                        return;
                    }
                }
            }
        }
    }

    pub fn start_close_animation_for_window(
        &mut self,
        renderer: &mut GlesRenderer,
        window: &W::Id,
        blocker: TransactionBlocker,
    ) {
        let _span = tracy_client::span!("Layout::start_close_animation_for_window");

        let overview_zoom = match &self.interactive_move {
            Some(InteractiveMoveState::Moving(move_)) if move_.tile.window().id() == window => self
                .monitor_for_output(&move_.output)
                .map_or_else(|| self.overview_zoom(), Monitor::overview_zoom),
            _ => self.overview_zoom(),
        };

        if let Some(InteractiveMoveState::Moving(move_)) = &mut self.interactive_move {
            if move_.tile.window().id() == window {
                let Some(snapshot) = move_.tile.take_unmap_snapshot() else {
                    return;
                };
                let tile_pos = move_.tile_render_location(overview_zoom);
                let tile_size = move_.tile.tile_size();

                let output = move_.output.clone();
                let pointer_pos_within_output = move_.pointer_pos_within_output;
                let Some(mon) = self.monitor_for_output_mut(&output) else {
                    return;
                };
                let Some((ws, ws_geo)) = mon.workspace_under(pointer_pos_within_output) else {
                    return;
                };
                let idx = mon.idx_of_ws(ws.id()).unwrap();
                let ws = &mut mon.workspaces[idx];

                let tile_pos = tile_pos - ws_geo.loc;
                ws.start_close_animation_for_tile(renderer, snapshot, tile_size, tile_pos, blocker);
                return;
            }
        }

        match &mut self.monitor_set {
            MonitorSet::Normal { monitors, .. } => {
                for mon in monitors {
                    if mon.sticky.has_window(window) {
                        mon.sticky
                            .start_close_animation_for_window(renderer, window, blocker);
                        return;
                    }

                    for ws in &mut mon.workspaces {
                        if ws.has_window(window) {
                            ws.start_close_animation_for_window(renderer, window, blocker);
                            return;
                        }
                    }
                }
            }
            MonitorSet::NoOutputs { workspaces, .. } => {
                for ws in workspaces {
                    if ws.has_window(window) {
                        ws.start_close_animation_for_window(renderer, window, blocker);
                        return;
                    }
                }
            }
        }
    }

    pub fn render_interactive_move_for_output<R: NiriRenderer>(
        &self,
        ctx: RenderCtx<R>,
        output: &Output,
        push: &mut dyn FnMut(InteractiveMoveRenderElement<R>),
    ) {
        if self.update_render_elements_time != self.clock.now() {
            error!("clock moved between updating render elements and rendering");
        }

        let Some(InteractiveMoveState::Moving(move_)) = &self.interactive_move else {
            return;
        };

        if &move_.output != output {
            return;
        }

        let scale = Scale::from(move_.output.current_scale().fractional_scale());
        let overview_zoom = self
            .monitor_for_output(output)
            .map_or_else(|| self.overview_zoom(), Monitor::overview_zoom);
        let pos_in_backdrop = move_.tile_render_location(overview_zoom);
        let xray_pos = XrayPos::new(pos_in_backdrop, overview_zoom);

        if let Some(hint) = &move_.floating_hint {
            hint.render(push);
        }

        move_
            .tile
            .render(ctx, pos_in_backdrop, xray_pos, true, &mut |elem| {
                push(
                    RescaleRenderElement::from_element(
                        elem,
                        pos_in_backdrop.to_physical_precise_round(scale),
                        overview_zoom,
                    )
                    .into(),
                );
            });
    }

    pub fn refresh(&mut self, is_active: bool) {
        let _span = tracy_client::span!("Layout::refresh");

        self.is_active = is_active;

        let mut ongoing_scrolling_dnd = self.dnd.is_some().then_some(true);

        if let Some(InteractiveMoveState::Moving(move_)) = &mut self.interactive_move {
            let win = move_.tile.window_mut();

            win.set_active_in_column(true);
            win.set_floating(move_.is_floating);
            win.set_sticky(move_.is_sticky);
            win.set_activated(true);

            win.set_interactive_resize(None);

            win.set_bounds(output_size(&move_.output).to_i32_round());

            win.send_pending_configure();
            win.refresh();

            ongoing_scrolling_dnd.get_or_insert(!move_.is_floating);
        } else if let Some(InteractiveMoveState::Starting { window_id, .. }) =
            &self.interactive_move
        {
            ongoing_scrolling_dnd.get_or_insert_with(|| {
                if self.is_sticky_window(window_id) {
                    false
                } else {
                    let (_, _, ws) = self
                        .workspaces()
                        .find(|(_, _, ws)| ws.has_window(window_id))
                        .unwrap();
                    !ws.is_floating(window_id)
                }
            });
        }

        match &mut self.monitor_set {
            MonitorSet::Normal {
                monitors,
                active_monitor_idx,
                ..
            } => {
                for (idx, mon) in monitors.iter_mut().enumerate() {
                    let is_active = self.is_active
                        && idx == *active_monitor_idx
                        && !matches!(self.interactive_move, Some(InteractiveMoveState::Moving(_)));

                    if ongoing_scrolling_dnd.is_some() && self.overview_open {
                        // Begin the scroll on new monitors and when opening the overview.
                        mon.dnd_scroll_gesture_begin();
                    } else if !self.overview_open {
                        mon.dnd_scroll_gesture_end();
                    }

                    // When a sticky window is focused, workspace windows are not active.
                    let ws_is_active = is_active && !mon.sticky_is_active();
                    for (ws_idx, ws) in mon.workspaces.iter_mut().enumerate() {
                        let is_focused = ws_is_active && ws_idx == mon.active_workspace_idx;
                        ws.refresh(ws_is_active, is_focused);

                        if let Some(is_scrolling) = ongoing_scrolling_dnd {
                            // Lock or unlock the view for scrolling interactive move.
                            if is_scrolling {
                                ws.dnd_scroll_gesture_begin();
                            } else {
                                ws.dnd_scroll_gesture_end();
                            }
                        } else {
                            // Cancel the view offset gesture after workspace switches, moves, etc.
                            if !self.overview_open && ws_idx != mon.active_workspace_idx {
                                ws.view_offset_gesture_end(None);
                            }
                        }
                    }

                    let sticky_is_active = is_active && mon.sticky_is_active();
                    mon.sticky.refresh(sticky_is_active, sticky_is_active, true);
                }
            }
            MonitorSet::NoOutputs { workspaces, .. } => {
                for ws in workspaces {
                    ws.refresh(false, false);
                    ws.view_offset_gesture_end(None);
                }
            }
        }
    }

    pub fn workspaces(
        &self,
    ) -> impl Iterator<Item = (Option<&Monitor<W>>, usize, &Workspace<W>)> + '_ {
        let (iter_normal, iter_no_outputs) = match &self.monitor_set {
            MonitorSet::Normal { monitors, .. } => {
                let it = monitors.iter().flat_map(|mon| {
                    mon.workspaces
                        .iter()
                        .enumerate()
                        .map(move |(idx, ws)| (Some(mon), idx, ws))
                });

                (Some(it), None)
            }
            MonitorSet::NoOutputs { workspaces } => {
                let it = workspaces
                    .iter()
                    .enumerate()
                    .map(|(idx, ws)| (None, idx, ws));

                (None, Some(it))
            }
        };

        let iter_normal = iter_normal.into_iter().flatten();
        let iter_no_outputs = iter_no_outputs.into_iter().flatten();
        iter_normal.chain(iter_no_outputs)
    }

    pub fn workspaces_mut(&mut self) -> impl Iterator<Item = &mut Workspace<W>> + '_ {
        let (iter_normal, iter_no_outputs) = match &mut self.monitor_set {
            MonitorSet::Normal { monitors, .. } => {
                let it = monitors
                    .iter_mut()
                    .flat_map(|mon| mon.workspaces.iter_mut());

                (Some(it), None)
            }
            MonitorSet::NoOutputs { workspaces } => {
                let it = workspaces.iter_mut();

                (None, Some(it))
            }
        };

        let iter_normal = iter_normal.into_iter().flatten();
        let iter_no_outputs = iter_no_outputs.into_iter().flatten();
        iter_normal.chain(iter_no_outputs)
    }

    fn workspace_for_window_mut(&mut self, window: &W::Id) -> Option<&mut Workspace<W>> {
        self.workspaces_mut().find(|ws| ws.has_window(window))
    }

    fn mirror_source_snapshot(&self, window: &W::Id) -> Option<MirrorSourceSnapshot<W::Id>> {
        if let Some(InteractiveMoveState::Moving(move_)) = &self.interactive_move {
            if move_.tile.window().id() == window {
                return Some(MirrorSourceSnapshot {
                    width: (!move_.is_floating && !move_.is_sticky).then_some(move_.width),
                    height: move_.height,
                    is_full_width: move_.is_full_width,
                    is_floating: move_.is_floating,
                    is_sticky: move_.is_sticky,
                    floating_window_size: move_.tile.floating_window_size,
                    is_pending_fullscreen: move_
                        .tile
                        .window()
                        .pending_sizing_mode()
                        .is_fullscreen(),
                    is_pending_maximized: move_.tile.window().pending_sizing_mode().is_maximized(),
                    is_windowed_fullscreen: move_.tile.window().is_pending_windowed_fullscreen(),
                    restore_to_floating: move_.tile.restore_to_floating,
                    sticky_restore_info: move_.tile.sticky_restore_info.clone(),
                });
            }
        }

        match &self.monitor_set {
            MonitorSet::Normal { monitors, .. } => monitors
                .iter()
                .find_map(|mon| mon.mirror_source_snapshot(window)),
            MonitorSet::NoOutputs { workspaces } => workspaces
                .iter()
                .find_map(|ws| ws.mirror_source_snapshot(window)),
        }
    }

    fn linked_mirror_state_snapshot(&self, window: &W::Id) -> Option<LinkedMirrorStateSnapshot> {
        if self
            .interactive_move
            .as_ref()
            .and_then(InteractiveMoveState::moving)
            .is_some_and(|move_| move_.tile.window().id() == window)
        {
            return None;
        }

        match &self.monitor_set {
            MonitorSet::Normal { monitors, .. } => monitors
                .iter()
                .find_map(|mon| mon.linked_mirror_state_snapshot(window)),
            MonitorSet::NoOutputs { workspaces } => workspaces
                .iter()
                .find_map(|ws| ws.linked_mirror_state_snapshot(window)),
        }
    }

    fn targets_interactively_moved_window(&self, window: Option<&W::Id>) -> bool {
        self.interactive_move
            .as_ref()
            .and_then(InteractiveMoveState::moving)
            .is_some_and(|move_| window.is_none_or(|window| window == move_.tile.window().id()))
    }

    /// Propagates the layout state of an interactively moved window after it is dropped.
    ///
    /// Linked mirrors can't be synced while they are being moved, so floating changes made during
    /// the move are applied to the real window here, and then to the rest of its linked mirrors.
    fn sync_linked_mirrors_after_interactive_move(&mut self, window: &W::Id) {
        if self.applying_linked_mirror_sync {
            return;
        }

        let Some(source) = self.linked_mirror_sync_root_for_window(window) else {
            return;
        };

        if &source != window {
            let floating = self
                .linked_mirror_state_snapshot(window)
                .map(|snapshot| snapshot.is_floating());
            let source_floating = self
                .linked_mirror_state_snapshot(&source)
                .map(|snapshot| snapshot.is_floating());
            if let (Some(floating), Some(source_floating)) = (floating, source_floating) {
                if floating != source_floating {
                    self.with_linked_mirror_sync_suppressed(|this| {
                        this.set_window_floating(Some(&source), floating);
                    });
                }
            }
        }

        self.sync_linked_mirrors_from_real(&source);
    }

    fn linked_mirror_real_target(&self, window: &W::Id) -> Option<W::Id> {
        let window = self.window_by_id(window)?;
        (window.is_mirror() && window.is_mirror_linked())
            .then(|| window.mirror_source_id().cloned())
            .flatten()
    }

    fn linked_mirror_real_target_for_focus(&self) -> Option<W::Id> {
        self.focus().and_then(|window| {
            (window.is_mirror() && window.is_mirror_linked())
                .then(|| window.mirror_source_id().cloned())
                .flatten()
        })
    }

    fn linked_mirror_ids_for_source(&self, source: &W::Id) -> Vec<W::Id> {
        self.windows()
            .filter(|(_, window)| {
                window.is_mirror()
                    && window.is_mirror_linked()
                    && window
                        .mirror_source_id()
                        .is_some_and(|mirror_source| mirror_source == source)
            })
            .map(|(_, window)| window.id().clone())
            .collect()
    }

    fn linked_mirror_sync_root_for_window(&self, window: &W::Id) -> Option<W::Id> {
        self.linked_mirror_real_target(window).or_else(|| {
            self.windows()
                .any(|(_, candidate)| {
                    candidate.is_mirror()
                        && candidate.is_mirror_linked()
                        && candidate
                            .mirror_source_id()
                            .is_some_and(|source| source == window)
                })
                .then(|| window.clone())
        })
    }

    fn linked_mirror_sync_root_for_focus(&self) -> Option<W::Id> {
        self.focus()
            .and_then(|window| self.linked_mirror_sync_root_for_window(window.id()))
    }

    fn with_linked_mirror_sync_suppressed<T>(&mut self, f: impl FnOnce(&mut Self) -> T) -> T {
        let was_suppressed = mem::replace(&mut self.applying_linked_mirror_sync, true);
        let rv = f(self);
        self.applying_linked_mirror_sync = was_suppressed;
        rv
    }

    fn sync_linked_mirrors_from_real(&mut self, source: &W::Id) {
        if self.applying_linked_mirror_sync {
            return;
        }

        let mirror_ids = self.linked_mirror_ids_for_source(source);
        if mirror_ids.is_empty() {
            return;
        }

        let Some(snapshot) = self.linked_mirror_state_snapshot(source) else {
            return;
        };

        self.with_linked_mirror_sync_suppressed(|this| {
            for mirror_id in mirror_ids {
                this.apply_linked_mirror_state_snapshot(&mirror_id, snapshot);
            }
        });
    }

    fn apply_linked_mirror_state_snapshot(
        &mut self,
        window: &W::Id,
        snapshot: LinkedMirrorStateSnapshot,
    ) {
        // This runs on every commit of the real window, so it must only touch what differs.
        // Otherwise, resize animations and view movement restart on every commit.
        let Some(mut current) = self.linked_mirror_state_snapshot(window) else {
            return;
        };

        if current.is_sticky != snapshot.is_sticky {
            self.toggle_window_sticky(Some(window));
            let Some(updated) = self.linked_mirror_state_snapshot(window) else {
                return;
            };
            current = updated;
        }

        if current.is_floating() != snapshot.is_floating() {
            self.set_window_floating(Some(window), snapshot.is_floating());
            let Some(updated) = self.linked_mirror_state_snapshot(window) else {
                return;
            };
            current = updated;
        }

        // Windowed and real fullscreen are exclusive, so leave real fullscreen first.
        if current.is_pending_fullscreen && !snapshot.is_pending_fullscreen {
            self.set_fullscreen(window, false);
        }

        match (current.placement, snapshot.placement) {
            (
                LinkedMirrorPlacementSnapshot::Floating { size: current_size },
                LinkedMirrorPlacementSnapshot::Floating { size },
            ) => {
                if current_size.w != size.w {
                    self.set_window_width(Some(window), SizeChange::SetFixed(size.w));
                }
                if current_size.h != size.h {
                    self.set_window_height(Some(window), SizeChange::SetFixed(size.h));
                }
            }
            (
                LinkedMirrorPlacementSnapshot::Tiling {
                    height: current_height,
                    ..
                },
                LinkedMirrorPlacementSnapshot::Tiling {
                    width,
                    is_full_width,
                    height,
                },
            ) => {
                // Width is stored per column, so this is a no-op when sharing the source column.
                self.set_window_column_width_state(window, width, is_full_width);

                // In a shared column, only one window can have a non-auto height, so syncing the
                // height would convert the real window's height and ping-pong.
                let shares_column = self
                    .linked_mirror_real_target(window)
                    .is_some_and(|source| self.tiled_windows_share_column(window, &source));
                if current_height != height && !shares_column {
                    self.set_window_height_state(window, height);
                }
            }
            // Can only happen if set_window_floating() didn't apply.
            _ => (),
        }

        let Some(current) = self.linked_mirror_state_snapshot(window) else {
            return;
        };

        if current.is_pending_maximized != snapshot.is_pending_maximized {
            self.set_maximized(window, snapshot.is_pending_maximized);
        }

        if current.is_windowed_fullscreen != snapshot.is_windowed_fullscreen {
            self.with_windows_mut(|mapped, _| {
                if mapped.id() == window {
                    mapped.request_windowed_fullscreen(snapshot.is_windowed_fullscreen);
                }
            });
        }

        if snapshot.is_pending_fullscreen && !current.is_pending_fullscreen {
            self.set_fullscreen(window, true);
        }

        self.with_tile_mut(window, |tile| {
            tile.restore_to_floating = snapshot.restore_to_floating;
        });
    }

    fn tiled_windows_share_column(&self, a: &W::Id, b: &W::Id) -> bool {
        self.workspaces().any(|(_, _, ws)| {
            ws.scrolling()
                .columns()
                .any(|col| col.contains(a) && col.contains(b))
        })
    }

    fn set_window_column_width_state(
        &mut self,
        window: &W::Id,
        width: ColumnWidth,
        is_full_width: bool,
    ) {
        if self.is_sticky_window(window) {
            return;
        }

        let Some(workspace) = self.workspace_for_window_mut(window) else {
            return;
        };
        workspace.set_window_column_width_state(window, width, is_full_width);
    }

    fn set_window_height_state(&mut self, window: &W::Id, height: WindowHeight) {
        if self.is_sticky_window(window) {
            return;
        }

        let Some(workspace) = self.workspace_for_window_mut(window) else {
            return;
        };
        workspace.set_window_height_state(window, height);
    }

    fn toggle_full_width_for_window(&mut self, window: &W::Id) {
        if let Some(InteractiveMoveState::Moving(move_)) = &mut self.interactive_move {
            if move_.tile.window().id() == window {
                return;
            }
        }

        if self.is_sticky_window(window) {
            return;
        }

        let Some(workspace) = self.workspace_for_window_mut(window) else {
            return;
        };
        workspace.toggle_full_width_for_window(window);
    }

    fn with_tile_mut(&mut self, window: &W::Id, f: impl FnOnce(&mut Tile<W>)) -> bool {
        let mut f = Some(f);

        if let Some(InteractiveMoveState::Moving(move_)) = &mut self.interactive_move {
            if move_.tile.window().id() == window {
                f.take().unwrap()(&mut move_.tile);
                return true;
            }
        }

        match &mut self.monitor_set {
            MonitorSet::Normal { monitors, .. } => {
                for mon in monitors {
                    if let Some(tile) = mon
                        .sticky
                        .tiles_mut()
                        .find(|tile| tile.window().id() == window)
                    {
                        f.take().unwrap()(tile);
                        return true;
                    }

                    for ws in &mut mon.workspaces {
                        if let Some(tile) = ws.tiles_mut().find(|tile| tile.window().id() == window)
                        {
                            f.take().unwrap()(tile);
                            return true;
                        }
                    }
                }
            }
            MonitorSet::NoOutputs { workspaces } => {
                for ws in workspaces {
                    if let Some(tile) = ws.tiles_mut().find(|tile| tile.window().id() == window) {
                        f.take().unwrap()(tile);
                        return true;
                    }
                }
            }
        }

        false
    }

    pub fn windows(&self) -> impl Iterator<Item = (Option<&Monitor<W>>, &W)> {
        let moving_window = self
            .interactive_move
            .as_ref()
            .and_then(|x| x.moving())
            .map(|move_| (self.monitor_for_output(&move_.output), move_.tile.window()))
            .into_iter();

        let sticky = self.monitors().flat_map(|mon| {
            mon.sticky
                .tiles()
                .map(move |tile| (Some(mon), tile.window()))
        });

        let rest = self
            .workspaces()
            .flat_map(|(mon, _, ws)| ws.windows().map(move |win| (mon, win)));

        moving_window.chain(sticky).chain(rest)
    }

    fn window_by_id(&self, window: &W::Id) -> Option<&W> {
        self.windows()
            .find_map(|(_, win)| (win.id() == window).then_some(win))
    }

    pub fn has_window(&self, window: &W::Id) -> bool {
        self.window_by_id(window).is_some()
    }

    pub fn is_sticky_window(&self, window: &W::Id) -> bool {
        self.monitors().any(|mon| mon.sticky_has_window(window))
    }

    /// The window's explicit cursor-capture value, if any.
    pub fn window_captures_cursor(&self, window: &W::Id) -> Option<bool> {
        self.window_by_id(window)
            .and_then(|win| win.effective_cursor_capture_rule())
    }

    pub fn is_overview_open(&self) -> bool {
        self.overview_open
    }
}

impl<W: LayoutElement> Default for MonitorSet<W> {
    fn default() -> Self {
        Self::NoOutputs { workspaces: vec![] }
    }
}

fn compute_overview_zoom(options: &Options, overview_progress: Option<f64>) -> f64 {
    // Clamp to some sane values.
    let overview_zoom = options.overview.zoom.clamp(0.0001, 0.75);

    if let Some(p) = overview_progress {
        (1. - p * (1. - overview_zoom)).max(0.0001)
    } else {
        1.
    }
}

/// Compute clamped zoom level with rubber-banding in log-space.
/// min_level and max_level define the zoom bounds (typically 1.0 and some max like 10.0).
pub fn clamp_zoom_level_with_rubber_band(level: f64, min_level: f64, max_level: f64) -> f64 {
    let log_level = level.ln();
    let log_min = min_level.ln();
    let log_max = max_level.ln();
    let clamped_log = ZOOM_GESTURE_RUBBER_BAND.clamp(log_min, log_max, log_level);
    clamped_log.exp()
}

/// Convert log-space position to zoom level.
/// start_level * exp(log_pos) gives the new zoom level.
pub fn log_pos_to_zoom_level(start_level: f64, log_pos: f64) -> f64 {
    start_level * log_pos.exp()
}
