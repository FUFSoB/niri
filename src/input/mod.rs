use std::any::Any;
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::time::Duration;

use calloop::timer::{TimeoutAction, Timer};
use calloop::RegistrationToken;
use input::event::gesture::GestureEventCoordinates as _;
use niri_config::{
    Action, Bind, Binds, BoundAction, Config, Key, ModKey, Modifiers, MruDirection, MruFilter,
    MruScope, OverviewMouseDragBehavior, SwitchBinds, Trigger, WorkspaceReference,
    ZoomIncrementType,
};
use niri_ipc::{LayoutSwitchTarget, PositionChange};
use smithay::backend::input::{
    AbsolutePositionEvent, Axis, AxisSource, ButtonState, Device, DeviceCapability, Event,
    GestureBeginEvent, GestureEndEvent, GesturePinchUpdateEvent as _, GestureSwipeUpdateEvent as _,
    InputEvent, InputTime, KeyState, KeyboardKeyEvent, Keycode, MouseButton, PointerAxisEvent,
    PointerButtonEvent, PointerMotionEvent, ProximityState, Switch, SwitchState, SwitchToggleEvent,
    TabletToolButtonEvent, TabletToolDescriptor, TabletToolEvent, TabletToolProximityEvent,
    TabletToolTipEvent, TabletToolTipState, TouchEvent, TouchSlot,
};
use smithay::backend::libinput::LibinputInputBackend;
use smithay::desktop::layer_map_for_output;
use smithay::input::dnd::DnDGrab;
use smithay::input::keyboard::{
    keysyms, FilterResult, KeyboardSource, Keysym, Layout, ModifiersState,
};
use smithay::input::pointer::{
    AxisFrame, ButtonEvent, CursorIcon, CursorImageStatus, Focus, GestureHoldBeginEvent,
    GestureHoldEndEvent, GesturePinchBeginEvent, GesturePinchEndEvent, GesturePinchUpdateEvent,
    GestureSwipeBeginEvent, GestureSwipeEndEvent, GestureSwipeUpdateEvent,
    GrabStartData as PointerGrabStartData, MotionEvent, PointerGrab, RelativeMotionEvent,
};
use smithay::input::tablet::tool::GrabStartData as TabletToolGrabStartData;
use smithay::input::tablet::{TabletDescriptor, TabletSeatHandler, TabletSeatTrait};
use smithay::input::touch::{
    DownEvent, GrabStartData as TouchGrabStartData, MotionEvent as TouchMotionEvent, TouchDownGrab,
    TouchHandle, UpEvent,
};
use smithay::input::{tablet, SeatHandler};
use smithay::output::Output;
use smithay::reexports::wayland_server::protocol::wl_data_source::WlDataSource;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::{
    Logical, Physical, Point, Rectangle, Scale, Serial, Transform, SERIAL_COUNTER,
};
use smithay::wayland::keyboard_shortcuts_inhibit::KeyboardShortcutsInhibitor;
use smithay::wayland::pointer_constraints::{with_pointer_constraint, PointerConstraint};
use smithay::wayland::shell::wlr_layer::{self, Layer};
use smithay::wayland::virtual_keyboard::VirtualKeyboardDevice;
use touch_overview_grab::TouchOverviewGrab;
use touch_swipe_grab::TouchSwipeGrab;

use self::click_grab::ClickGrab;
use self::mirror_click_grab::{MirrorClickGrab, MirrorTouchDownGrab};
use self::mirror_view_grab::{MirrorViewGrab, MirrorViewGrabMode};
use self::move_grab::MoveGrab;
use self::pick_color_grab::PickColorGrab;
use self::pick_window_grab::PickWindowGrab;
use self::resize_grab::ResizeGrab;
use self::spatial_movement_grab::SpatialMovementGrab;
#[cfg(feature = "dbus")]
use crate::dbus::freedesktop_a11y::KbMonBlock;
#[cfg(feature = "dbus")]
use crate::dbus::gnome_shell::GlobalShortcutsPortalBinds;
use crate::layout::scrolling::ScrollDirection;
use crate::layout::{ActivateWindow, AddWindowTarget, HitType, LayoutElement as _};
use crate::niri::{CastTarget, Niri, PendingTouchFocus, PointerVisibility, State};
use crate::protocols::xx_hotkey::XxHotkeyManagerState;
use crate::ui::mru::{WindowMru, WindowMruUi};
use crate::ui::screenshot_ui::ScreenshotUi;
use crate::utils::transaction::Transaction;
use crate::utils::{
    center, get_monotonic_time, ipc_transform_to_smithay, with_toplevel_role, CastSessionId,
    ResizeEdge,
};
use crate::window::mapped::MappedId;
use crate::window::Mapped;

pub mod backend_ext;
pub mod click_grab;
pub mod mirror_click_grab;
pub mod mirror_view_grab;
pub mod move_grab;
pub mod pick_color_grab;
pub mod pick_window_grab;
pub mod resize_grab;
pub mod scroll_swipe_gesture;
pub mod scroll_tracker;
pub mod spatial_movement_grab;
pub mod swipe_tracker;
pub mod touch_overview_grab;
pub mod touch_swipe_grab;

use backend_ext::{NiriInputBackend as InputBackend, NiriInputDevice as _};

pub const DOUBLE_CLICK_TIME: Duration = Duration::from_millis(400);
const MIRROR_VIEW_STEP_FRACTION: f64 = 0.1;
const MIRROR_ZOOM_STEP: &str = "+0.25";
const MIRROR_UNZOOM_STEP: &str = "-0.25";
const BTN_TOUCH: u32 = 0x14a;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TabletData {
    pub aspect_ratio: f64,
}

#[derive(Debug, Clone, Hash, PartialEq, Eq)]
pub struct TabletToolPress {
    pub tool: TabletToolDescriptor,
    pub button: u32,
}

pub enum AnyStartData<D: SeatHandler + TabletSeatHandler> {
    Pointer(PointerGrabStartData<D>),
    Touch(TouchGrabStartData<D>),
    TabletTool(TabletToolGrabStartData<D>),
}

impl<D: SeatHandler + TabletSeatHandler> AnyStartData<D> {
    pub fn location(&self) -> Point<f64, Logical> {
        match self {
            AnyStartData::Pointer(x) => x.location,
            AnyStartData::Touch(x) => x.location,
            AnyStartData::TabletTool(x) => x.location,
        }
    }

    pub fn unwrap_pointer(&self) -> &PointerGrabStartData<D> {
        match self {
            AnyStartData::Pointer(x) => x,
            AnyStartData::Touch(_) | AnyStartData::TabletTool(_) => {
                panic!("start_data is not Pointer")
            }
        }
    }

    pub fn unwrap_touch(&self) -> &TouchGrabStartData<D> {
        match self {
            AnyStartData::Pointer(_) | AnyStartData::TabletTool(_) => {
                panic!("start_data is not Touch")
            }
            AnyStartData::Touch(x) => x,
        }
    }

    pub fn unwrap_tablet_tool(&self) -> &TabletToolGrabStartData<D> {
        match self {
            AnyStartData::Pointer(_) | AnyStartData::Touch(_) => {
                panic!("start_data is not TabletTool")
            }
            AnyStartData::TabletTool(x) => x,
        }
    }

    pub fn is_pointer(&self) -> bool {
        matches!(self, Self::Pointer(_))
    }

    pub fn is_touch(&self) -> bool {
        matches!(self, Self::Touch(_))
    }

    pub fn is_tablet_tool(&self) -> bool {
        matches!(self, Self::TabletTool(_))
    }
}

/// What to do with a key event that the keyboard filter looked at.
#[derive(Debug)]
enum ShouldInterceptResult {
    /// Forward the event to the focused client.
    Forward,
    /// Forward the event to the focused client, and handle the given bind.
    ForwardAndHandle(Bind),
    /// Do not forward the event, and handle the given bind.
    InterceptAndHandle(Bind),
    /// Do not forward the event, and do nothing else.
    InterceptOnly,
}

impl ShouldInterceptResult {
    pub fn should_forward(&self) -> bool {
        match self {
            ShouldInterceptResult::Forward | ShouldInterceptResult::ForwardAndHandle(_) => true,
            ShouldInterceptResult::InterceptAndHandle(_) | ShouldInterceptResult::InterceptOnly => {
                false
            }
        }
    }

    pub fn into_bind(self) -> Option<Bind> {
        match self {
            ShouldInterceptResult::ForwardAndHandle(bind)
            | ShouldInterceptResult::InterceptAndHandle(bind) => Some(bind),
            ShouldInterceptResult::Forward | ShouldInterceptResult::InterceptOnly => None,
        }
    }
}

impl State {
    fn create_window_mirror(&mut self, id: Option<u64>) {
        let window = match id {
            Some(id) => self
                .niri
                .layout
                .windows()
                .find(|(_, mapped)| mapped.id().get() == id)
                .map(|(_, mapped)| (mapped.id(), Mapped::new_mirror(mapped))),
            None => self
                .niri
                .layout
                .focus()
                .map(|mapped| (mapped.id(), Mapped::new_mirror(mapped))),
        };

        if let Some((source_id, mirror)) = window {
            self.niri.layout.add_window_mirror(
                &source_id,
                mirror,
                AddWindowTarget::NextTo(&source_id),
                ActivateWindow::Smart,
            );
            self.niri.queue_redraw_all();
        }
    }

    fn toggle_window_mirror_link(&mut self, id: Option<u64>) -> bool {
        let window = match id {
            Some(id) => self
                .niri
                .layout
                .windows()
                .find(|(_, mapped)| mapped.id().get() == id && mapped.is_mirror())
                .map(|(_, mapped)| mapped.id()),
            None => self
                .niri
                .layout
                .focus()
                .and_then(|mapped| mapped.is_mirror().then(|| mapped.id())),
        };
        let Some(window) = window else {
            return false;
        };

        self.niri.layout.toggle_window_mirror_link(&window)
    }

    fn active_zoom_output(&self, requested_output: Option<&str>) -> Option<Output> {
        let output = match requested_output {
            Some(name) => self.niri.output_by_name_match(name).cloned(),
            None => self
                .niri
                .screenshot_ui
                .selection_output()
                .cloned()
                .or_else(|| self.niri.layout.active_output().cloned()),
        }?;
        self.niri
            .layout
            .has_zoom_for_output(&output)
            .then_some(output)
    }

    fn parse_zoom_level(&self, level: &str, current_level: f64) -> Option<f64> {
        let factor_str = level.trim();
        let is_relative = factor_str.starts_with('+') || factor_str.starts_with('-');
        let max_zoom = self.niri.config.borrow().zoom.max_zoom;
        match factor_str.parse::<f64>() {
            Ok(f) if !is_relative => Some(f.clamp(1.0, max_zoom)),
            Ok(delta) => {
                let increment_type = &self.niri.config.borrow().zoom.increment_type;
                let new_level = match increment_type {
                    ZoomIncrementType::Linear => current_level + delta,
                    ZoomIncrementType::Exponential => (current_level.ln() + delta).exp(),
                };
                Some(new_level.clamp(1.0, max_zoom))
            }
            Err(_) => {
                tracing::warn!("Failed to parse zoom level: {}", level);
                None
            }
        }
    }

    fn target_mirror_window(&self, id: Option<u64>) -> Option<crate::window::mapped::MappedId> {
        match id {
            Some(id) => self
                .niri
                .layout
                .windows()
                .find(|(_, mapped)| mapped.id().get() == id && mapped.is_mirror())
                .map(|(_, mapped)| mapped.id()),
            None => self
                .niri
                .layout
                .focus()
                .and_then(|mapped| mapped.is_mirror().then(|| mapped.id())),
        }
    }

    fn with_target_mirror_window(
        &mut self,
        id: Option<u64>,
        mut f: impl FnMut(&mut Mapped),
    ) -> bool {
        let Some(window) = self.target_mirror_window(id) else {
            return false;
        };

        let mut updated = false;
        self.niri.layout.with_windows_mut(|mapped, _| {
            if mapped.id() == window {
                f(mapped);
                updated = true;
            }
        });
        updated
    }

    fn set_window_mirror_zoom(&mut self, id: Option<u64>, level: &str) -> bool {
        let Some(window) = self.target_mirror_window(id) else {
            return false;
        };
        let Some(current_level) = self
            .niri
            .layout
            .windows()
            .find(|(_, mapped)| mapped.id() == window)
            .map(|(_, mapped)| mapped.mirror_zoom())
        else {
            return false;
        };
        let Some(target_level) = self.parse_zoom_level(level, current_level) else {
            return false;
        };
        self.with_target_mirror_window(Some(window.get()), |mapped| {
            mapped.set_mirror_zoom(target_level);
        })
    }

    fn set_window_mirror_transform(
        &mut self,
        id: Option<u64>,
        transform: niri_ipc::Transform,
    ) -> bool {
        self.with_target_mirror_window(id, |mapped| {
            mapped.set_mirror_transform(ipc_transform_to_smithay(transform));
        })
    }

    fn set_window_mirror_center_x(&mut self, id: Option<u64>, change: PositionChange) -> bool {
        self.with_target_mirror_window(id, |mapped| {
            mapped.set_mirror_center_x(change);
        })
    }

    fn set_window_mirror_center_y(&mut self, id: Option<u64>, change: PositionChange) -> bool {
        self.with_target_mirror_window(id, |mapped| {
            mapped.set_mirror_center_y(change);
        })
    }

    fn pan_window_mirror_x(&mut self, id: Option<u64>, delta_fraction: f64) -> bool {
        self.with_target_mirror_window(id, |mapped| {
            mapped.pan_mirror_view_x_by_visible_fraction(delta_fraction);
        })
    }

    fn pan_window_mirror_y(&mut self, id: Option<u64>, delta_fraction: f64) -> bool {
        self.with_target_mirror_window(id, |mapped| {
            mapped.pan_mirror_view_y_by_visible_fraction(delta_fraction);
        })
    }

    fn reset_window_mirror_view(&mut self, id: Option<u64>) -> bool {
        self.with_target_mirror_window(id, |mapped| {
            mapped.reset_mirror_view();
        })
    }

    fn current_mirror_drag_target(
        &self,
    ) -> Option<(
        crate::window::mapped::MappedId,
        Point<f64, Logical>,
        Point<f64, Logical>,
        f64,
    )> {
        let pointer = self.niri.seat.get_pointer().unwrap();
        let location = pointer.current_location();
        let (_, pos_within_output) = self.niri.output_under(location)?;
        let contents = self.niri.contents_under(location);
        let Some((window, HitType::Input { win_pos })) = contents.window else {
            return None;
        };
        let mapped = self
            .niri
            .layout
            .windows()
            .find(|(_, mapped)| mapped.id() == window && mapped.is_mirror())
            .map(|(_, mapped)| mapped)?;
        let mirror_local = pos_within_output - win_pos + mapped.buf_loc().to_f64();
        let source_point = mapped.mirror_point_to_source(mirror_local)?;
        Some((window, mirror_local, source_point, mapped.mirror_zoom()))
    }

    fn toggle_ignore_opacity_window_rule(&mut self, mut matches: impl FnMut(&Mapped) -> bool) {
        let mut changed = false;
        self.niri.layout.with_windows_mut(|mapped, _| {
            if matches(mapped) && mapped.rules().opacity.is_some_and(|o| o != 1.) {
                mapped.toggle_ignore_opacity_window_rule();
                changed = true;
            }
        });

        if changed {
            // FIXME: granular
            self.niri.queue_redraw_all();
        }
    }

    fn try_start_move_window_interactively(&mut self, button_code: u32, serial: Serial) -> bool {
        let pointer = self.niri.seat.get_pointer().unwrap();
        if pointer.is_grabbed() {
            return false;
        }

        let Some(window) = self.niri.window_under_cursor().map(|mapped| mapped.id()) else {
            return false;
        };
        let is_overview_open = self.niri.layout.is_overview_open();
        let location = pointer.current_location();

        if !is_overview_open {
            self.niri.layout.activate_window(&window);
        }

        let start_data = PointerGrabStartData {
            focus: None,
            button: button_code,
            location,
        };
        let start_data = AnyStartData::Pointer(start_data);
        let icon = CursorIcon::Grabbing;
        let Some(grab) = MoveGrab::new(self, start_data, window, false, Some(icon)) else {
            return false;
        };

        pointer.set_grab(self, grab, serial, Focus::Clear);
        if !is_overview_open {
            self.niri
                .cursor_manager
                .set_compositor_cursor_image(CursorImageStatus::Named(icon));
        }
        self.niri.queue_redraw_all();
        true
    }

    fn try_start_overview_move_window_interactively(
        &mut self,
        button_code: u32,
        serial: Serial,
    ) -> bool {
        let pointer = self.niri.seat.get_pointer().unwrap();
        if pointer.is_grabbed() {
            return false;
        }

        let Some(window) = self.niri.window_under_cursor().map(|mapped| mapped.id()) else {
            return false;
        };

        let start_data = PointerGrabStartData {
            focus: None,
            button: button_code,
            location: pointer.current_location(),
        };
        let start_data = AnyStartData::Pointer(start_data);
        let Some(grab) = MoveGrab::new(self, start_data, window, false, None) else {
            return false;
        };

        pointer.set_grab(self, grab, serial, Focus::Clear);
        self.niri.queue_redraw_all();
        true
    }

    fn try_start_legacy_overview_spatial_movement(
        &mut self,
        button_code: u32,
        serial: Serial,
    ) -> bool {
        let pointer = self.niri.seat.get_pointer().unwrap();
        if pointer.is_grabbed() {
            return false;
        }

        let Some((output, ws)) = self.niri.workspace_under_cursor(true) else {
            return false;
        };
        let ws_id = ws.id();
        let ws_idx = self.niri.layout.find_workspace_by_id(ws_id).unwrap().0;

        self.niri.layout.focus_output(&output);

        let location = pointer.current_location();
        let start_data = PointerGrabStartData {
            focus: None,
            button: button_code,
            location,
        };
        self.niri
            .layout
            .pointer_view_offset_gesture_begin(&output, Some(ws_idx));
        let grab = SpatialMovementGrab::new(start_data, output, ws_id, true);
        pointer.set_grab(self, grab, serial, Focus::Clear);
        self.niri
            .cursor_manager
            .set_compositor_cursor_image(CursorImageStatus::Named(CursorIcon::AllScroll));

        self.niri.queue_redraw_all();
        true
    }

    fn try_start_resize_window_interactively(&mut self, button_code: u32, serial: Serial) -> bool {
        let pointer = self.niri.seat.get_pointer().unwrap();
        if pointer.is_grabbed() {
            return false;
        }

        let Some(mapped) = self.niri.window_under_cursor() else {
            return false;
        };
        let window = mapped.id();
        let is_floating = mapped.is_floating();
        let last = (!is_floating)
            .then(|| mapped.last_interactive_resize_start().get())
            .flatten();
        let location = pointer.current_location();
        let (output, pos_within_output) = match self.niri.output_under(location) {
            Some(rv) => rv,
            None => return false,
        };
        let edges = self
            .niri
            .layout
            .resize_edges_under(output, pos_within_output)
            .unwrap_or(ResizeEdge::empty());
        if edges.is_empty() {
            return false;
        }
        let time = get_monotonic_time();
        if let Some((last_time, last_edges)) = last {
            if time.saturating_sub(last_time) <= DOUBLE_CLICK_TIME {
                let intersection = edges.intersection(last_edges);
                if intersection.intersects(ResizeEdge::LEFT_RIGHT) {
                    self.niri.layout.activate_window(&window);
                    self.niri.layout.toggle_full_width();
                    self.niri.layout.with_windows_mut(|mapped, _| {
                        if mapped.id() == window {
                            mapped.last_interactive_resize_start().set(None);
                        }
                    });
                    self.niri.queue_redraw_all();
                    return true;
                }
                if intersection.intersects(ResizeEdge::TOP_BOTTOM) {
                    self.niri.layout.activate_window(&window);
                    self.niri.layout.reset_window_height(Some(&window));
                    self.niri.layout.with_windows_mut(|mapped, _| {
                        if mapped.id() == window {
                            mapped.last_interactive_resize_start().set(None);
                        }
                    });
                    self.niri.queue_redraw_all();
                    return true;
                }
            }
        }

        self.niri.layout.activate_window(&window);
        if !self.niri.layout.interactive_resize_begin(window, edges) {
            return false;
        }

        self.niri.layout.with_windows_mut(|mapped, _| {
            if mapped.id() == window {
                if is_floating {
                    mapped.last_interactive_resize_start().set(None);
                } else {
                    mapped
                        .last_interactive_resize_start()
                        .set(Some((time, edges)));
                }
            }
        });

        let start_data = PointerGrabStartData {
            focus: None,
            button: button_code,
            location,
        };
        let start_data = AnyStartData::Pointer(start_data);
        let grab = ResizeGrab::new(start_data, window);
        pointer.set_grab(self, grab, serial, Focus::Clear);
        self.niri
            .cursor_manager
            .set_compositor_cursor_image(CursorImageStatus::Named(edges.cursor_icon()));
        self.niri.queue_redraw_all();
        true
    }

    fn try_start_move_view_or_switch_workspace_interactively(
        &mut self,
        button_code: u32,
        serial: Serial,
    ) -> bool {
        let pointer = self.niri.seat.get_pointer().unwrap();
        if pointer.is_grabbed() {
            return false;
        }

        let is_overview_open = self.niri.layout.is_overview_open();
        let output_ws = if is_overview_open {
            self.niri.workspace_under_cursor(true)
        } else {
            self.niri.output_under_cursor().and_then(|output| {
                let mon = self.niri.layout.monitor_for_output(&output)?;
                Some((output, mon.active_workspace_ref()))
            })
        };
        let Some((output, ws)) = output_ws else {
            return false;
        };
        let ws_id = ws.id();

        self.niri.layout.focus_output(&output);

        let start_data = PointerGrabStartData {
            focus: None,
            button: button_code,
            location: pointer.current_location(),
        };
        let grab = SpatialMovementGrab::new(start_data, output, ws_id, false);
        pointer.set_grab(self, grab, serial, Focus::Clear);
        self.niri
            .cursor_manager
            .set_compositor_cursor_image(CursorImageStatus::Named(CursorIcon::AllScroll));
        self.niri.queue_redraw_all();
        true
    }

    fn try_start_window_mirror_view_grab(
        &mut self,
        button_code: u32,
        serial: Serial,
        mode: MirrorViewGrabMode,
    ) -> bool {
        let pointer = self.niri.seat.get_pointer().unwrap();
        if pointer.is_grabbed() {
            return false;
        }

        let Some((window, mirror_local, source_point, zoom)) = self.current_mirror_drag_target()
        else {
            return false;
        };

        self.niri.layout.activate_window(&window);

        let start_data = PointerGrabStartData {
            focus: None,
            button: button_code,
            location: pointer.current_location(),
        };
        let grab = MirrorViewGrab::new(start_data, window, mode, mirror_local, source_point, zoom);
        pointer.set_grab(self, grab, serial, Focus::Clear);
        self.niri.queue_redraw_all();
        true
    }

    fn try_start_mouse_drag_action(
        &mut self,
        action: &Action,
        button_code: u32,
        serial: Serial,
    ) -> bool {
        match action {
            Action::MoveWindowInteractively => {
                self.try_start_move_window_interactively(button_code, serial)
            }
            Action::ResizeWindowInteractively => {
                self.try_start_resize_window_interactively(button_code, serial)
            }
            Action::MoveViewOrSwitchWorkspaceInteractively => {
                self.try_start_move_view_or_switch_workspace_interactively(button_code, serial)
            }
            Action::PanWindowMirrorInteractively => {
                self.try_start_window_mirror_view_grab(button_code, serial, MirrorViewGrabMode::Pan)
            }
            Action::ZoomWindowMirrorInteractively => self.try_start_window_mirror_view_grab(
                button_code,
                serial,
                MirrorViewGrabMode::Zoom,
            ),
            _ => false,
        }
    }

    fn sync_pointer_to_position(&mut self, pos: Point<f64, Logical>) {
        let pointer = self.niri.seat.get_pointer().unwrap();
        pointer.set_location(pos);
        self.niri.pointer_contents = self.niri.contents_under(pos);
    }

    fn drive_pointer_grab_from_tablet_motion(&mut self, pos: Point<f64, Logical>, time: InputTime) {
        let pointer = self.niri.seat.get_pointer().unwrap();
        let under = self.niri.contents_under(pos);
        self.niri.pointer_contents.clone_from(&under);

        pointer.motion(
            self,
            under.surface,
            &MotionEvent {
                location: pos,
                serial: SERIAL_COUNTER.next_serial(),
                time,
            },
        );
        pointer.frame(self);
        self.niri.maybe_activate_pointer_constraint();
    }

    fn find_tablet_bind(&mut self, trigger: Trigger, mods: ModifiersState) -> Option<Bind> {
        let modifiers = modifiers_from_state(mods);
        if !self.niri.window_mru_ui.is_open()
            && !self.niri.mods_with_tablet_binds.contains(&modifiers)
        {
            return None;
        }

        let mod_key = self.backend.mod_key(&self.niri.config.borrow());
        let bind = self.find_pointer_bind(mod_key, trigger, mods)?;

        (!self.niri.screenshot_ui.is_open() || bind_allowed_during_screenshot(&bind, true))
            .then_some(bind)
    }

    fn try_start_tablet_drag_action(
        &mut self,
        action: &Action,
        press: &TabletToolPress,
        pos: Point<f64, Logical>,
        time: InputTime,
    ) -> bool {
        self.sync_pointer_to_position(pos);

        let serial = SERIAL_COUNTER.next_serial();
        let started = if self.niri.layout.is_overview_open()
            && matches!(action, Action::MoveWindowInteractively)
        {
            self.try_start_overview_move_window_interactively(press.button, serial)
        } else {
            self.try_start_mouse_drag_action(action, press.button, serial)
        };
        if !started {
            return false;
        }

        let pointer = self.niri.seat.get_pointer().unwrap();
        pointer.button(
            self,
            &ButtonEvent {
                button: press.button,
                state: ButtonState::Pressed,
                serial,
                time,
            },
        );
        pointer.frame(self);
        self.niri.active_tablet_grab = Some(press.clone());
        true
    }

    fn maybe_handle_tablet_bind_press(
        &mut self,
        trigger: Trigger,
        press: TabletToolPress,
        pos: Option<Point<f64, Logical>>,
        time: InputTime,
    ) -> bool {
        let mods = self.niri.seat.get_keyboard().unwrap().modifier_state();
        let Some(bind) = self.find_tablet_bind(trigger, mods) else {
            return false;
        };

        if let Some(action) = bind.press_action().filter(|a| is_mouse_drag_action(a)) {
            let Some(pos) = pos else {
                return false;
            };
            if self.niri.is_locked() {
                return false;
            }
            let action = action.clone();
            if !self.try_start_tablet_drag_action(&action, &press, pos, time) {
                return false;
            }
            self.niri.suppressed_tablet_presses.insert(press.clone());
            if should_record_release_bind(
                &bind,
                self.niri.is_locked(),
                self.niri.screenshot_ui.is_open(),
                &self.niri.bind_cooldown_timers,
            ) {
                self.niri.pending_tablet_release_binds.insert(press, bind);
            }
            return true;
        }

        self.niri.suppressed_tablet_presses.insert(press.clone());
        if should_record_release_bind(
            &bind,
            self.niri.is_locked(),
            self.niri.screenshot_ui.is_open(),
            &self.niri.bind_cooldown_timers,
        ) {
            self.niri
                .pending_tablet_release_binds
                .insert(press, bind.clone());
        }
        if bind.has_press() {
            self.handle_bind(bind, true, time);
        }
        true
    }

    fn finish_suppressed_tablet_press(&mut self, press: &TabletToolPress, time: InputTime) -> bool {
        let release_bind = self.niri.pending_tablet_release_binds.remove(press);

        if !self.niri.suppressed_tablet_presses.remove(press) {
            return false;
        }

        if self.niri.active_tablet_grab.as_ref() == Some(press) {
            self.release_active_tablet_grab(time);
        }

        if let Some(bind) = release_bind {
            self.handle_bind(bind, false, time);
        }

        true
    }

    fn release_active_tablet_grab(&mut self, time: InputTime) -> bool {
        let Some(press) = self.niri.active_tablet_grab.take() else {
            return false;
        };

        let serial = SERIAL_COUNTER.next_serial();
        let pointer = self.niri.seat.get_pointer().unwrap();
        pointer.button(
            self,
            &ButtonEvent {
                button: press.button,
                state: ButtonState::Released,
                serial,
                time,
            },
        );
        pointer.frame(self);
        true
    }

    pub(crate) fn abort_active_tablet_drag_action(&mut self, time: InputTime) -> bool {
        let Some(press) = self.niri.active_tablet_grab.clone() else {
            return false;
        };

        self.niri.suppressed_tablet_presses.remove(&press);
        self.release_active_tablet_grab(time)
    }

    fn clear_suppressed_tablet_presses_for_tool(
        &mut self,
        tool: &TabletToolDescriptor,
        time: InputTime,
    ) {
        let suppressed: Vec<_> = self
            .niri
            .suppressed_tablet_presses
            .iter()
            .filter(|press| press.tool == *tool)
            .cloned()
            .collect();

        for press in suppressed {
            self.finish_suppressed_tablet_press(&press, time);
        }
    }

    pub fn process_input_event<I: InputBackend + 'static>(&mut self, event: InputEvent<I>)
    where
        I::Device: 'static, // Needed for downcasting.
    {
        let _span = tracy_client::span!("process_input_event");

        // Make sure some logic like workspace clean-up has a chance to run before doing actions.
        self.niri.advance_animations();

        if self.niri.monitors_active {
            // Notify the idle-notifier of activity.
            if should_notify_activity(&event) {
                self.niri.notify_activity();
            }
        } else {
            // Power on monitors if they were off.
            if should_activate_monitors(&event) {
                self.niri.activate_monitors(&mut self.backend);

                // Notify the idle-notifier of activity only if we're also powering on the
                // monitors.
                self.niri.notify_activity();
            }
        }

        if should_reset_pointer_inactivity_timer(&event) {
            self.niri.reset_pointer_inactivity_timer();
        }

        let hide_hotkey_overlay =
            self.niri.hotkey_overlay.is_open() && should_hide_hotkey_overlay(&event);

        let hide_exit_confirm_dialog =
            self.niri.exit_confirm_dialog.is_open() && should_hide_exit_confirm_dialog(&event);

        let mut consumed_by_a11y = false;
        use InputEvent::*;
        match event {
            DeviceAdded { device } => self.on_device_added(device),
            DeviceRemoved { device } => self.on_device_removed(device),
            Keyboard { event } => self.on_keyboard::<I>(event, &mut consumed_by_a11y),
            PointerMotion { event } => self.on_pointer_motion::<I>(event),
            PointerMotionAbsolute { event } => self.on_pointer_motion_absolute::<I>(event),
            PointerButton { event } => self.on_pointer_button::<I>(event),
            PointerAxis { event } => self.on_pointer_axis::<I>(event),
            TabletToolAxis { event } => self.on_tablet_tool_axis::<I>(event),
            TabletToolTip { event } => self.on_tablet_tool_tip::<I>(event),
            TabletToolProximity { event } => self.on_tablet_tool_proximity::<I>(event),
            TabletToolButton { event } => self.on_tablet_tool_button::<I>(event),
            // These are not wired in Smithay's wp_tablet implementation yet.
            TabletPadButton { event: _ } => (),
            TabletPadRing { event: _ } => (),
            TabletPadStrip { event: _ } => (),
            GestureSwipeBegin { event } => self.on_gesture_swipe_begin::<I>(event),
            GestureSwipeUpdate { event } => self.on_gesture_swipe_update::<I>(event),
            GestureSwipeEnd { event } => self.on_gesture_swipe_end::<I>(event),
            GesturePinchBegin { event } => self.on_gesture_pinch_begin::<I>(event),
            GesturePinchUpdate { event } => self.on_gesture_pinch_update::<I>(event),
            GesturePinchEnd { event } => self.on_gesture_pinch_end::<I>(event),
            GestureHoldBegin { event } => self.on_gesture_hold_begin::<I>(event),
            GestureHoldEnd { event } => self.on_gesture_hold_end::<I>(event),
            TouchDown { event } => self.on_touch_down::<I>(event),
            TouchMotion { event } => self.on_touch_motion::<I>(event),
            TouchUp { event } => self.on_touch_up::<I>(event),
            TouchCancel { event } => self.on_touch_cancel::<I>(event),
            TouchFrame { event } => self.on_touch_frame::<I>(event),
            SwitchToggle { event } => self.on_switch_toggle::<I>(event),
            Special(_) => (),
        }

        // Don't hide overlays if consumed by a11y, so that you can use the screen reader
        // navigation keys.
        if consumed_by_a11y {
            return;
        }

        // Do this last so that screenshot still gets it.
        if hide_hotkey_overlay && self.niri.hotkey_overlay.hide() {
            self.niri.queue_redraw_all();
        }

        if hide_exit_confirm_dialog && self.niri.exit_confirm_dialog.hide() {
            self.niri.queue_redraw_all();
        }
    }

    pub fn process_libinput_event(&mut self, event: &mut InputEvent<LibinputInputBackend>) {
        let _span = tracy_client::span!("process_libinput_event");

        match event {
            InputEvent::DeviceAdded { device } => {
                self.niri.devices.insert(device.clone());

                if device.has_capability(input::DeviceCapability::TabletTool) {
                    match device.size() {
                        Some((w, h)) => {
                            let aspect_ratio = w / h;
                            let data = TabletData { aspect_ratio };
                            self.niri.tablets.insert(device.clone(), data);
                        }
                        None => {
                            warn!("tablet tool device has no size");
                        }
                    }
                }

                if device.has_capability(input::DeviceCapability::Keyboard) {
                    if let Some(led_state) = self
                        .niri
                        .seat
                        .get_keyboard()
                        .map(|keyboard| keyboard.led_state())
                    {
                        device.led_update(led_state.into());
                    }
                }

                if device.has_capability(input::DeviceCapability::Touch) {
                    self.niri.touch.insert(device.clone());
                }

                apply_libinput_settings(
                    &self.niri.config.borrow().input,
                    device,
                    self.niri.touchpad_disabled_by_toggle,
                );
            }
            InputEvent::DeviceRemoved { device } => {
                self.niri.touch.remove(device);
                self.niri.tablets.remove(device);
                self.niri.devices.remove(device);
            }
            _ => (),
        }
    }

    fn on_device_added(&mut self, device: impl Device) {
        if device.has_capability(DeviceCapability::TabletTool) {
            let tablet_seat = self.niri.seat.tablet_seat();

            let desc = TabletDescriptor::from(&device);
            tablet_seat.add_wp_tablet(&self.niri.display_handle, &desc);
        }
        if device.has_capability(DeviceCapability::Touch) && self.niri.seat.get_touch().is_none() {
            self.niri.seat.add_touch();
        }
    }

    fn on_device_removed(&mut self, device: impl Device) {
        if device.has_capability(DeviceCapability::TabletTool) {
            let tablet_seat = self.niri.seat.tablet_seat();

            let desc = TabletDescriptor::from(&device);
            tablet_seat.remove_tablet(&desc);

            // If there are no tablets in seat we can remove all tools
            if tablet_seat.count_tablets() == 0 {
                tablet_seat.clear_tools();
            }
        }
        if device.has_capability(DeviceCapability::Touch) && self.niri.touch.is_empty() {
            self.niri.seat.remove_touch();
        }
    }

    /// Computes the rectangle that covers all outputs in global space.
    fn global_bounding_rectangle(&self) -> Option<Rectangle<i32, Logical>> {
        self.niri.global_space.outputs().fold(
            None,
            |acc: Option<Rectangle<i32, Logical>>, output| {
                self.niri
                    .global_space
                    .output_geometry(output)
                    .map(|geo| acc.map(|acc| acc.merge(geo)).unwrap_or(geo))
            },
        )
    }

    /// Computes the cursor position for the tablet event.
    ///
    /// This function handles the tablet output mapping, as well as coordinate clamping and aspect
    /// ratio correction.
    fn compute_tablet_position<I: InputBackend>(
        &self,
        event: &(impl Event<I> + TabletToolEvent<I>),
    ) -> Option<Point<f64, Logical>>
    where
        I::Device: 'static,
    {
        let device_output = event.device().output(self);
        let device_output = device_output.filter(|output| self.niri.output_exists(output));
        let device_output = device_output.as_ref();
        let mapped_output = device_output.or_else(|| self.niri.output_for_tablet());

        // If the tablet is configured to map to the focused window, use that window's geometry on
        // the mapped output (or on the focused output if no specific output is mapped).
        let map_to_focused_window = self.niri.config.borrow().input.tablet.map_to_focused_window;
        // But only if the keyboard focus is on the layout, so that it doesn't trigger on the lock
        // screen and such.
        let window_target = if map_to_focused_window && self.niri.keyboard_focus.is_layout() {
            let output = mapped_output.or_else(|| self.niri.layout.active_output());
            output.and_then(|output| {
                let monitor = self.niri.layout.monitor_for_output(output)?;
                let mut rect = monitor.active_window_visual_rectangle()?;
                let output_geo = self.niri.global_space.output_geometry(output)?;
                rect.loc += output_geo.loc.to_f64();
                Some((rect, output))
            })
        } else {
            None
        };

        let (target_geo, keep_ratio, px, transform) = if let Some((rect, output)) = window_target {
            (
                rect,
                true,
                1. / output.current_scale().fractional_scale(),
                output.current_transform(),
            )
        } else if let Some(output) = mapped_output {
            let geo = self.niri.global_space.output_geometry(output).unwrap();
            (
                geo.to_f64(),
                true,
                1. / output.current_scale().fractional_scale(),
                output.current_transform(),
            )
        } else {
            let geo = self.global_bounding_rectangle()?.to_f64();

            // FIXME: this 1 px size should ideally somehow be computed for the rightmost output
            // corresponding to the position on the right when clamping.
            let output = self.niri.global_space.outputs().next().unwrap();
            let scale = output.current_scale().fractional_scale();

            // Do not keep ratio for the unified mode as this is what OpenTabletDriver expects.
            (geo, false, 1. / scale, Transform::Normal)
        };

        let mut pos = {
            let size = transform.invert().transform_size(target_geo.size);
            transform.transform_point_in(event.position_transformed(size.to_i32_round()), &size)
        };

        if keep_ratio {
            pos.x /= target_geo.size.w;
            pos.y /= target_geo.size.h;

            let device = event.device();
            if let Some(device) = (&device as &dyn Any).downcast_ref::<input::Device>() {
                if let Some(data) = self.niri.tablets.get(device) {
                    // This code does the same thing as mutter with "keep aspect ratio" enabled.
                    let size = transform.invert().transform_size(target_geo.size);
                    let output_aspect_ratio = size.w / size.h;
                    let ratio = data.aspect_ratio / output_aspect_ratio;

                    if ratio > 1. {
                        pos.x *= ratio;
                    } else {
                        pos.y /= ratio;
                    }
                }
            };

            pos.x *= target_geo.size.w;
            pos.y *= target_geo.size.h;
        }

        pos.x = pos.x.clamp(0.0, target_geo.size.w - px);
        pos.y = pos.y.clamp(0.0, target_geo.size.h - px);
        Some(pos + target_geo.loc)
    }

    fn is_inhibiting_shortcuts(&self) -> bool {
        self.niri
            .keyboard_focus
            .surface()
            .and_then(|surface| {
                self.niri
                    .keyboard_shortcuts_inhibiting_surfaces
                    .get(surface)
            })
            .is_some_and(KeyboardShortcutsInhibitor::is_active)
    }

    pub(crate) fn flush_lost_keyboard_state(&mut self, time: InputTime) {
        let keyboard = self.niri.seat.get_keyboard().unwrap();
        let mut pressed_keys = keyboard.pressed_keys().into_iter().collect::<Vec<_>>();
        pressed_keys.sort_unstable();

        for keycode in pressed_keys {
            let serial = SERIAL_COUNTER.next_serial();
            // Keys still held by another source (e.g. a virtual keyboard) are absorbed here.
            let Some((_, mods_changed)) = keyboard.input_intercept(
                KeyboardSource::MAIN,
                self,
                keycode,
                KeyState::Released,
                |_, _, _| (),
            ) else {
                continue;
            };

            // Only forward releases for keys that were forwarded on press.
            if !self.niri.suppressed_keys.contains(&keycode) {
                keyboard.input_forward(
                    self,
                    keycode,
                    KeyState::Released,
                    serial,
                    time,
                    mods_changed,
                );
            }
        }

        // Run the release actions of held binds and forget the rest of the input state.
        self.release_held_inputs(time);

        self.niri.screenshot_ui.set_space_down(false);

        if self.niri.window_mru_ui.is_open() {
            self.niri.cancel_mru();
        }
    }

    fn on_keyboard<I: InputBackend>(
        &mut self,
        event: I::KeyboardKeyEvent,
        consumed_by_a11y: &mut bool,
    ) where
        I::Device: 'static,
    {
        let device = event.device();
        let virtual_keyboard = (&device as &dyn Any).downcast_ref::<VirtualKeyboardDevice>();

        // Restore the real keymap if required (the virtual keyboard uses its own one).
        if virtual_keyboard.is_none() {
            self.restore_configured_keymap();
        }

        // Keys from a virtual keyboard are tracked separately from the physical
        // ones, otherwise, a virtual keyboard sending a key already held by
        // another keyboard (an IME, e.g., fcitx, forwarding keys it got through its
        // grab) would release it prematurely.
        //
        // Note that keyboard shortcuts can still be pressed across multiple
        // keyboards even with this, as intended.
        let source = virtual_keyboard.map_or(KeyboardSource::MAIN, |device| device.source());

        let mod_key = self.backend.mod_key(&self.niri.config.borrow());

        let serial = SERIAL_COUNTER.next_serial();
        let time = Event::time(&event);
        let pressed = event.state() == KeyState::Pressed;

        // Stop bind key repeat on any release. This won't work 100% correctly in cases like:
        // 1. Press Mod
        // 2. Press Left (repeat starts)
        // 3. Press PgDown (new repeat starts)
        // 4. Release Left (PgDown repeat stops)
        // But it's good enough for now.
        // FIXME: handle this properly.
        if !pressed {
            if let Some(token) = self.niri.bind_repeat_timer.take() {
                self.niri.event_loop.remove(token);
            }
        }

        if pressed {
            self.hide_cursor_if_needed();
        }

        let is_inhibiting_shortcuts = self.is_inhibiting_shortcuts();

        // Accessibility modifier grabs should override XKB state changes (e.g. Caps Lock), so we
        // need to process them before keyboard.input() below.
        //
        // Other accessibility-grabbed keys should still update our XKB state, but not cause any
        // other changes.
        #[cfg(feature = "dbus")]
        let block = {
            let block = self.a11y_process_key(
                Duration::from_micros(time.micros()),
                event.key_code(),
                event.state(),
            );
            if block != KbMonBlock::Pass {
                *consumed_by_a11y = true;
            }
            // The accessibility modifier first press must not change XKB state, so we return
            // early here.
            if block == KbMonBlock::ModifierFirstPress {
                // A pending release action recorded for the key must still run.
                if !pressed {
                    if let Some(bind) = self.niri.pending_release_binds.remove(&event.key_code()) {
                        self.niri.suppressed_keys.remove(&event.key_code());
                        self.handle_bind(bind, false, time);
                    }
                }
                return;
            }
            block
        };

        // We can't use smithay's `input` here because we want to forward _and_ handle
        // events for modifier keys. This lets us do things like bind Control_L to an
        // action without confusing applications about its state.
        let keyboard = self.niri.seat.get_keyboard().unwrap();
        let Some((result, mods_changed)) = keyboard.input_intercept(
            source,
            self,
            event.key_code(),
            event.state(),
            |this, mods, keysym| {
                // Start/stop compositor-side key repeat.
                //
                // We do it here inside the input_intercept() filter closure because by now
                // input_intercept() had reconciled keys from different keyboard `source`s.
                //
                // Keys that are consumed_by_a11y don't make it to suppressed_keys,
                // so we need to check for it explicitly.
                //
                // !pressed is not strictly needed but it's good to have just in case
                // (it can only cancel an ongoing repeat).
                if !*consumed_by_a11y || !pressed {
                    // Past this point, a key press that doesn't make it to the client will end up
                    // in suppressed_keys, so we can start the compositor-side key repeat helper.
                    this.niri.key_repeat.key_event(
                        &keyboard,
                        event.key_code(),
                        event.state(),
                        time,
                        |state, key_code, time| {
                            if state.niri.suppressed_keys.contains(&key_code) {
                                return;
                            }

                            let keyboard = state.niri.seat.get_keyboard().unwrap();
                            let serial = SERIAL_COUNTER.next_serial();
                            keyboard.input_repeat(
                                state,
                                key_code,
                                serial,
                                time,
                                |_state, _mods, _keysym| FilterResult::<()>::Forward,
                            );
                        },
                    );
                }

                let key_code = keysym.raw_code();
                let modifiers = modifiers_from_state(*mods);

                // When resolving a bind, we can try three keysyms:
                // - modified: the actual final keysym we got by pressing this key
                // - raw: keysym from the 0th layer of the current layout (usually lowercase letter)
                // - raw_ascii: keysym from the same key on an ASCII layout
                // (if raw isn't ASCII itself)
                let (modified, raw, raw_ascii) = {
                    let xkb = keysym.xkb();
                    let xkb = xkb.lock().unwrap();

                    // SAFETY: xkb_state does not outlive xkb.
                    let (modified, layout) = unsafe {
                        let xkb_state = xkb.state();
                        (
                            xkb_state.key_get_one_sym(key_code),
                            Layout(xkb_state.key_get_layout(key_code)),
                        )
                    };
                    let modified = (modified != Keysym::NoSymbol).then_some(modified);

                    let raw_sym = |layout| {
                        let raw_syms = xkb.raw_syms_for_key_in_layout(key_code, layout);

                        // Match the xkb_key_get_one_sym() logic.
                        if raw_syms.len() == 1 {
                            Some(raw_syms[0])
                        } else {
                            None
                        }
                    };

                    let raw = raw_sym(layout);

                    // We include numbers and symbols too to have more binds working on us,ru and
                    // avoid some surprising behavior.
                    let is_ascii = |keysym: Keysym| {
                        keysym.key_char().is_some_and(|key| key.is_ascii_graphic())
                    };

                    let mut raw_ascii = None;

                    // Only check if raw is ASCII and not modified, so that e.g. pressing Shift
                    // does not change the fallback behavior on layouts where raw isn't ASCII but
                    // the shifted key is.
                    if !raw.is_some_and(is_ascii) {
                        // Haven't seen a latin keysym yet; try to find.
                        for layout in xkb.layouts().filter(|l| *l != layout) {
                            if let Some(raw) = raw_sym(layout) {
                                if is_ascii(raw) {
                                    raw_ascii = Some(raw);
                                    break;
                                }
                            }
                        }
                    }

                    (modified, raw, raw_ascii)
                };

                // Avoid unnecessary lookups if raw is the same as modified.
                let raw = raw.filter(|k| Some(*k) != modified);

                // We don't differentiate between raw and raw_ascii when it comes to bind handling.
                let raw = match (raw, raw_ascii) {
                    (None, None) => &[][..],
                    (None, Some(b)) => &[b][..],
                    (Some(a), None) => &[a][..],
                    (Some(a), Some(b)) => &[a, b][..],
                };

                // After updating XKB state from accessibility-grabbed keys, return right away and
                // don't handle them.
                #[cfg(feature = "dbus")]
                if block != KbMonBlock::Pass {
                    // HACK: there's a slight problem with this code. Here we filter out keys
                    // consumed by accessibility from getting sent to the Wayland client. However,
                    // the Wayland client can still receive these keys from the wl_keyboard
                    // enter/modifiers events. In particular, this can easily happen when opening
                    // the Orca actions menu with Orca + Shift + A: in most cases, when this menu
                    // opens, Shift is still held down, so the menu receives it in
                    // wl_keyboard.enter/modifiers. Then the menu won't react to Enter presses
                    // until the user taps Shift again to "release" it (since the initial Shift
                    // release will be intercepted here).
                    //
                    // I don't think there's any good way of dealing with this apart from keeping a
                    // separate xkb state for accessibility, so that we can track the pressed
                    // modifiers without accidentally leaking them to wl_keyboard.enter. So for now
                    // let's forward modifier releases to the clients here to deal with the most
                    // common case.
                    if !pressed {
                        // The accessibility handler consumes the release.
                        // So, make sure to run any pending release actions.
                        let bind = this.niri.pending_release_binds.remove(&key_code);
                        this.niri.suppressed_keys.remove(&key_code);

                        let forward = matches!(
                            modified,
                            Some(
                                Keysym::Shift_L
                                    | Keysym::Shift_R
                                    | Keysym::Control_L
                                    | Keysym::Control_R
                                    | Keysym::Super_L
                                    | Keysym::Super_R
                                    | Keysym::Alt_L
                                    | Keysym::Alt_R
                            )
                        );
                        return bind_intercept_result(bind, forward);
                    }

                    return ShouldInterceptResult::InterceptOnly;
                }

                if this.niri.exit_confirm_dialog.is_open() && pressed {
                    if modified == Some(Keysym::Return) {
                        info!("quitting after confirming exit dialog");
                        this.niri.stop_signal.stop();
                    }

                    // Don't send this press to any clients.
                    this.niri.suppressed_keys.insert(key_code);
                    return ShouldInterceptResult::InterceptOnly;
                }

                // Check if all modifiers were released while the MRU UI was open. If so, close the
                // UI (which will also transfer the focus to the current MRU UI selection).
                if this.niri.window_mru_ui.is_open() && !pressed && modifiers.is_empty() {
                    this.do_action(Action::MruConfirm, false, time);

                    // A pending release action recorded for the key must still run if it
                    // closed the MRU instead of going through the regular bind lookup.
                    return released_key_intercept_result(
                        &mut this.niri.suppressed_keys,
                        &mut this.niri.pending_release_binds,
                        key_code,
                    );
                }

                if pressed && modified == Some(Keysym::Escape) {
                    // Cancel certain grabs on Escape.
                    let pointer = this.niri.seat.get_pointer().unwrap();
                    if pointer
                        .with_grab(|_, grab| Self::grab_can_be_cancelled_with_esc(grab))
                        .unwrap_or(false)
                    {
                        pointer.unset_grab(this, serial, time);
                        this.abort_active_tablet_drag_action(time);
                        this.niri.suppressed_keys.insert(key_code);
                        return ShouldInterceptResult::InterceptOnly;
                    }
                }

                if modified == Some(Keysym::space) {
                    this.niri.screenshot_ui.set_space_down(pressed);
                }

                if pressed {
                    this.niri.cancel_interrupted_release_binds();
                }

                let is_locked = this.niri.is_locked();
                let is_in_screenshot = this.niri.screenshot_ui.is_open();
                let res = {
                    let config = this.niri.config.borrow();
                    let bindings = make_binds_iter(
                        &config,
                        &this.niri.screenshot_ui,
                        &mut this.niri.window_mru_ui,
                        &this.niri.xx_hotkey_state,
                        #[cfg(feature = "dbus")]
                        &this.niri.global_shortcuts_portal_binds,
                        this.niri.keyboard_focus.is_overview(),
                        modifiers,
                    );

                    should_intercept_key(
                        &mut this.niri.suppressed_keys,
                        &mut this.niri.pending_release_binds,
                        &this.niri.bind_cooldown_timers,
                        bindings,
                        mod_key,
                        key_code,
                        modified,
                        raw,
                        pressed,
                        modifiers,
                        this.niri.config.borrow().input.disable_power_key_handling,
                        is_inhibiting_shortcuts,
                        is_locked,
                        is_in_screenshot,
                    )
                };

                if res.should_forward() {
                    if pressed && this.handle_focus_on_type_in_overview(modified) {
                        // Update keyboard focus right away so that input_forward() below
                        // sends the key to this newly focused surface.
                        //
                        // In case of track-layout "window", this will also switch to the target
                        // layout before forwarding the key.
                        this.update_keyboard_focus();
                    }

                    // Interaction with the active window, immediately update the active window's
                    // focus timestamp without waiting for a possible pending MRU lock-in delay.
                    this.niri.mru_apply_keyboard_commit();
                }

                res
            },
        ) else {
            return;
        };

        if result.should_forward() {
            // Forward the key to client.
            keyboard.input_forward(
                self,
                event.key_code(),
                event.state(),
                serial,
                time,
                mods_changed,
            );
        } else if mods_changed {
            keyboard.advertise_modifier_state(self);
        }

        // Handle the bind, if the result came with one.
        if let Some(bind) = result.into_bind() {
            if pressed && bind.repeat {
                self.start_bind_repeat(bind.clone());
            }
            self.handle_bind(bind, pressed, time);
        }
    }

    fn start_bind_repeat(&mut self, bind: Bind) {
        if !bind.repeat {
            return;
        }

        // Stop the previous key repeat if any.
        if let Some(token) = self.niri.bind_repeat_timer.take() {
            self.niri.event_loop.remove(token);
        }

        let config = self.niri.config.borrow();
        let config = &config.input.keyboard;

        let repeat_rate = config.repeat_rate;
        if repeat_rate == 0 {
            return;
        }
        let repeat_duration = Duration::from_secs_f64(1. / f64::from(repeat_rate));

        let repeat_timer =
            Timer::from_duration(Duration::from_millis(u64::from(config.repeat_delay)));

        let token = self
            .niri
            .event_loop
            .insert_source(repeat_timer, move |_, _, state| {
                // We don't get an InputTime from the timer (only an instant). Just use now instead.
                // It should be close enough.
                let time = InputTime::now();
                state.handle_bind(bind.clone(), true, time);
                TimeoutAction::ToDuration(repeat_duration)
            })
            .unwrap();

        self.niri.bind_repeat_timer = Some(token);
    }

    fn hide_cursor_if_needed(&mut self) {
        // If the pointer is already invisible, don't reset it back to Hidden causing one frame
        // of hover.
        if !self.niri.pointer_visibility.is_visible() {
            return;
        }

        if !self.niri.config.borrow().cursor.hide_when_typing {
            return;
        }

        // niri keeps this set only while actively using a tablet, which means the cursor position
        // is likely to change almost immediately, causing pointer_visibility to just flicker back
        // and forth.
        if self.niri.tablet_cursor_location.is_some() {
            return;
        }

        self.niri.pointer_visibility = PointerVisibility::Hidden;
        self.niri.queue_redraw_all();
    }

    pub fn handle_bind(&mut self, bind: Bind, pressed: bool, time: InputTime) {
        let allowed_when_locked = bind_allowed_when_locked(&bind, pressed);
        let allowed_during_screenshot = bind_allowed_during_screenshot(&bind, pressed);

        // Check this first so that it doesn't trigger the cooldown.
        if self.niri.is_locked() && !allowed_when_locked {
            return;
        }
        if self.niri.screenshot_ui.is_open() && !allowed_during_screenshot {
            return;
        }

        // Check to see if we are under a cooldown.
        // We apply the cooldown to the press action for press-only and press/release.
        // We apply the cooldown to the release action for release-only.
        if pressed == bind.has_press() {
            if let Some(cooldown) = bind.cooldown {
                match self.niri.bind_cooldown_timers.entry(bind.key) {
                    // The bind is on cooldown, so don't run its action.
                    Entry::Occupied(_) => return,
                    Entry::Vacant(entry) => {
                        let timer = Timer::from_duration(cooldown);
                        let token = self
                            .niri
                            .event_loop
                            .insert_source(timer, move |_, _, state| {
                                if state.niri.bind_cooldown_timers.remove(&bind.key).is_none() {
                                    error!("bind cooldown timer entry disappeared");
                                }
                                TimeoutAction::Drop
                            })
                            .unwrap();
                        entry.insert(token);
                    }
                }
            }
        }

        let Some(action) = bind.into_action(pressed) else {
            return;
        };

        self.do_action(action, allowed_when_locked, time);
    }

    /// Forgets all held inputs, running the release actions of anything that was still held.
    pub fn release_held_inputs(&mut self, time: InputTime) {
        let mut binds = Vec::new();
        binds.extend(
            self.niri
                .pending_release_binds
                .drain()
                .map(|(_, bind)| bind),
        );
        binds.extend(
            self.niri
                .pending_mouse_release_binds
                .drain()
                .map(|(_, bind)| bind),
        );
        binds.extend(
            self.niri
                .pending_tablet_release_binds
                .drain()
                .map(|(_, bind)| bind),
        );

        // Forget the rest of the input state: the releases will never arrive.
        self.niri.clear_input_state();

        for bind in binds {
            self.handle_bind(bind, false, time);
        }
    }

    pub fn do_action(&mut self, action: Action, allow_when_locked: bool, time: InputTime) {
        if self.niri.is_locked() && !(allow_when_locked || allowed_when_locked(&action)) {
            return;
        }

        // The finger landed before the action, so it focuses before the action.
        self.niri.apply_pending_touch_focus();
        if let Some(touch) = self.niri.seat.get_touch() {
            touch.cancel(self);
        }

        match action {
            Action::Quit(skip_confirmation) => {
                if !skip_confirmation && self.niri.exit_confirm_dialog.show() {
                    self.niri.queue_redraw_all();
                    return;
                }

                info!("quitting as requested");
                self.niri.stop_signal.stop()
            }
            Action::ChangeVt(vt) => {
                // Changing VT may not deliver the key releases, so treat the held inputs as
                // released while the session is still usable.
                self.flush_lost_keyboard_state(time);

                self.backend.change_vt(vt as i32);
            }
            Action::Suspend => {
                // Suspend may not deliver the key releases, so treat the held inputs as
                // released before suspending.
                self.flush_lost_keyboard_state(time);

                self.backend.suspend();
            }
            Action::PowerKeySuspend => {
                // Don't let the key press that woke the system up put it right back to sleep.
                if self.niri.should_ignore_power_key() {
                    return;
                }

                self.do_action(Action::Suspend, allow_when_locked, time);
            }
            Action::PowerOffMonitors => {
                self.niri.deactivate_monitors(&mut self.backend);
            }
            Action::PowerOnMonitors => {
                self.niri.activate_monitors(&mut self.backend);
            }
            Action::MoveWindowInteractively
            | Action::ResizeWindowInteractively
            | Action::MoveViewOrSwitchWorkspaceInteractively
            | Action::PanWindowMirrorInteractively
            | Action::ZoomWindowMirrorInteractively => {}
            Action::ToggleDebugTint => {
                self.backend.toggle_debug_tint();
                self.niri.queue_redraw_all();
            }
            Action::DebugToggleOpaqueRegions => {
                self.niri.debug_draw_opaque_regions = !self.niri.debug_draw_opaque_regions;
                self.niri.queue_redraw_all();
            }
            Action::DebugToggleDamage => {
                self.niri.debug_toggle_damage();
            }
            Action::ToggleTouchpad => {
                self.niri.touchpad_disabled_by_toggle = !self.niri.touchpad_disabled_by_toggle;
                let config = self.niri.config.borrow();
                for mut device in self.niri.devices.iter().cloned() {
                    if device.config_tap_finger_count() > 0 {
                        apply_libinput_settings(
                            &config.input,
                            &mut device,
                            self.niri.touchpad_disabled_by_toggle,
                        );
                    }
                }
            }
            Action::ToggleTouchscreenGestures => {
                let enabled = self.niri.touchscreen_gestures_enabled();
                self.niri.touchscreen_gestures_override = Some(!enabled);
            }
            Action::EnableTouchscreenGestures => {
                self.niri.touchscreen_gestures_override = Some(true);
            }
            Action::DisableTouchscreenGestures => {
                self.niri.touchscreen_gestures_override = Some(false);
            }
            Action::Spawn(command) => {
                let (token, _) = self.niri.activation_state.create_external_token(None);
                self.spawner.spawn(command, Some(token.clone()));
            }
            Action::SpawnSh(command) => {
                let (token, _) = self.niri.activation_state.create_external_token(None);
                self.spawner.spawn_sh(command, Some(token.clone()));
            }
            Action::DoScreenTransition(delay_ms) => {
                self.backend.with_primary_renderer(|renderer| {
                    self.niri.do_screen_transition(renderer, delay_ms);
                });
            }
            Action::ScreenshotScreen(write_to_disk, show_pointer, send_notification, path) => {
                let active = self.niri.layout.active_output().cloned();
                if let Some(active) = active {
                    self.backend.with_primary_renderer(|renderer| {
                        if let Err(err) = self.niri.screenshot(
                            renderer,
                            &active,
                            write_to_disk,
                            show_pointer,
                            send_notification,
                            path,
                        ) {
                            warn!("error taking screenshot: {err:?}");
                        }
                    });
                }
            }
            Action::ConfirmScreenshot { write_to_disk } => {
                self.confirm_screenshot(write_to_disk);
            }
            Action::CancelScreenshot => {
                if !self.niri.screenshot_ui.is_open() {
                    return;
                }

                self.niri.screenshot_ui.close();
                self.niri.cursor_manager.clear_compositor_cursor_image();
                self.niri.queue_redraw_all();
            }
            Action::ScreenshotTogglePointer => {
                self.niri.screenshot_ui.toggle_pointer();
                self.niri.queue_redraw_all();
            }
            Action::Screenshot(show_cursor, send_notification, path) => {
                self.open_screenshot_ui(show_cursor, send_notification, path);
                self.niri.cancel_mru();
            }
            Action::ScreenshotWindow(write_to_disk, show_pointer, send_notification, path) => {
                let focus = self.niri.layout.focus_with_output();
                if let Some((mapped, output)) = focus {
                    self.backend.with_primary_renderer(|renderer| {
                        if let Err(err) = self.niri.screenshot_window(
                            renderer,
                            output,
                            mapped,
                            write_to_disk,
                            show_pointer,
                            send_notification,
                            path,
                        ) {
                            warn!("error taking screenshot: {err:?}");
                        }
                    });
                }
            }
            Action::ScreenshotWindowById {
                id,
                write_to_disk,
                show_pointer,
                send_notification,
                path,
            } => {
                let id = MappedId::specific(id);
                if let Some((mapped, Some(output))) = self.niri.find_mapped_output_by_id(id) {
                    self.backend.with_primary_renderer(|renderer| {
                        if let Err(err) = self.niri.screenshot_window(
                            renderer,
                            output,
                            mapped,
                            write_to_disk,
                            show_pointer,
                            send_notification,
                            path,
                        ) {
                            warn!("error taking screenshot: {err:?}");
                        }
                    });
                }
            }
            Action::ToggleKeyboardShortcutsInhibit => {
                if let Some(inhibitor) = self.niri.keyboard_focus.surface().and_then(|surface| {
                    self.niri
                        .keyboard_shortcuts_inhibiting_surfaces
                        .get(surface)
                }) {
                    if inhibitor.is_active() {
                        inhibitor.inactivate();
                    } else {
                        inhibitor.activate();
                    }
                }
            }
            Action::CloseWindow => {
                let focus = self
                    .niri
                    .layout
                    .focus()
                    .map(|mapped| (mapped.id(), mapped.is_mirror()));
                if let Some((id, true)) = focus {
                    self.niri
                        .stop_casts_for_target(CastTarget::Window { id: id.get() });
                    self.niri.window_mru_ui.remove_window(id);
                    self.niri.layout.remove_window(&id, Transaction::new());
                    self.niri.queue_redraw_all();
                } else if let Some((id, false)) = focus {
                    if let Some((_, mapped)) =
                        self.niri.layout.windows().find(|(_, m)| m.id() == id)
                    {
                        mapped.toplevel().send_close();
                    }
                }
            }
            Action::CloseWindowById(id) => {
                let window = self
                    .niri
                    .layout
                    .windows()
                    .find(|(_, m)| m.id().get() == id)
                    .map(|(_, mapped)| (mapped.id(), mapped.is_mirror()));
                if let Some((id, true)) = window {
                    self.niri
                        .stop_casts_for_target(CastTarget::Window { id: id.get() });
                    self.niri.window_mru_ui.remove_window(id);
                    self.niri.layout.remove_window(&id, Transaction::new());
                    self.niri.queue_redraw_all();
                } else if let Some((id, false)) = window {
                    if let Some((_, mapped)) =
                        self.niri.layout.windows().find(|(_, m)| m.id() == id)
                    {
                        mapped.toplevel().send_close();
                    }
                }
            }
            Action::CreateWindowMirror => {
                self.create_window_mirror(None);
            }
            Action::CreateWindowMirrorById(id) => {
                self.create_window_mirror(Some(id));
            }
            Action::ToggleWindowMirrorLink => {
                if self.toggle_window_mirror_link(None) {
                    self.niri.queue_redraw_all();
                }
            }
            Action::ToggleWindowMirrorLinkById(id) => {
                if self.toggle_window_mirror_link(Some(id)) {
                    self.niri.queue_redraw_all();
                }
            }
            Action::SetWindowMirrorZoom(level) => {
                if self.set_window_mirror_zoom(None, &level) {
                    self.niri.queue_redraw_all();
                }
            }
            Action::SetWindowMirrorZoomById { id, level } => {
                if self.set_window_mirror_zoom(Some(id), &level) {
                    self.niri.queue_redraw_all();
                }
            }
            Action::SetWindowMirrorTransform(transform) => {
                if self.set_window_mirror_transform(None, transform) {
                    self.niri.queue_redraw_all();
                }
            }
            Action::SetWindowMirrorTransformById { id, transform } => {
                if self.set_window_mirror_transform(Some(id), transform) {
                    self.niri.queue_redraw_all();
                }
            }
            Action::SetWindowMirrorCenterX(change) => {
                if self.set_window_mirror_center_x(None, change) {
                    self.niri.queue_redraw_all();
                }
            }
            Action::SetWindowMirrorCenterXById { id, change } => {
                if self.set_window_mirror_center_x(Some(id), change) {
                    self.niri.queue_redraw_all();
                }
            }
            Action::SetWindowMirrorCenterY(change) => {
                if self.set_window_mirror_center_y(None, change) {
                    self.niri.queue_redraw_all();
                }
            }
            Action::SetWindowMirrorCenterYById { id, change } => {
                if self.set_window_mirror_center_y(Some(id), change) {
                    self.niri.queue_redraw_all();
                }
            }
            Action::ResetWindowMirrorView => {
                if self.reset_window_mirror_view(None) {
                    self.niri.queue_redraw_all();
                }
            }
            Action::ResetWindowMirrorViewById(id) => {
                if self.reset_window_mirror_view(Some(id)) {
                    self.niri.queue_redraw_all();
                }
            }
            Action::MoveWindowMirrorViewLeft => {
                if self.pan_window_mirror_x(None, -MIRROR_VIEW_STEP_FRACTION) {
                    self.niri.queue_redraw_all();
                }
            }
            Action::MoveWindowMirrorViewLeftById(id) => {
                if self.pan_window_mirror_x(Some(id), -MIRROR_VIEW_STEP_FRACTION) {
                    self.niri.queue_redraw_all();
                }
            }
            Action::MoveWindowMirrorViewRight => {
                if self.pan_window_mirror_x(None, MIRROR_VIEW_STEP_FRACTION) {
                    self.niri.queue_redraw_all();
                }
            }
            Action::MoveWindowMirrorViewRightById(id) => {
                if self.pan_window_mirror_x(Some(id), MIRROR_VIEW_STEP_FRACTION) {
                    self.niri.queue_redraw_all();
                }
            }
            Action::MoveWindowMirrorViewUp => {
                if self.pan_window_mirror_y(None, -MIRROR_VIEW_STEP_FRACTION) {
                    self.niri.queue_redraw_all();
                }
            }
            Action::MoveWindowMirrorViewUpById(id) => {
                if self.pan_window_mirror_y(Some(id), -MIRROR_VIEW_STEP_FRACTION) {
                    self.niri.queue_redraw_all();
                }
            }
            Action::MoveWindowMirrorViewDown => {
                if self.pan_window_mirror_y(None, MIRROR_VIEW_STEP_FRACTION) {
                    self.niri.queue_redraw_all();
                }
            }
            Action::MoveWindowMirrorViewDownById(id) => {
                if self.pan_window_mirror_y(Some(id), MIRROR_VIEW_STEP_FRACTION) {
                    self.niri.queue_redraw_all();
                }
            }
            Action::ZoomWindowMirrorIn => {
                if self.set_window_mirror_zoom(None, MIRROR_ZOOM_STEP) {
                    self.niri.queue_redraw_all();
                }
            }
            Action::ZoomWindowMirrorInById(id) => {
                if self.set_window_mirror_zoom(Some(id), MIRROR_ZOOM_STEP) {
                    self.niri.queue_redraw_all();
                }
            }
            Action::ZoomWindowMirrorOut => {
                if self.set_window_mirror_zoom(None, MIRROR_UNZOOM_STEP) {
                    self.niri.queue_redraw_all();
                }
            }
            Action::ZoomWindowMirrorOutById(id) => {
                if self.set_window_mirror_zoom(Some(id), MIRROR_UNZOOM_STEP) {
                    self.niri.queue_redraw_all();
                }
            }
            Action::FullscreenWindow => {
                let focus = self.niri.layout.focus().map(|m| m.id());
                if let Some(window) = focus {
                    self.niri.layout.toggle_fullscreen(&window);
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::FullscreenWindowById(id) => {
                let window = self.niri.layout.windows().find(|(_, m)| m.id().get() == id);
                let window = window.map(|(_, m)| m.id());
                if let Some(window) = window {
                    self.niri.layout.toggle_fullscreen(&window);
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::ToggleWindowedFullscreen => {
                let focus = self.niri.layout.focus().map(|m| m.id());
                if let Some(window) = focus {
                    self.niri.layout.toggle_windowed_fullscreen(&window);
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::ToggleWindowedFullscreenById(id) => {
                let window = self.niri.layout.windows().find(|(_, m)| m.id().get() == id);
                let window = window.map(|(_, m)| m.id());
                if let Some(window) = window {
                    self.niri.layout.toggle_windowed_fullscreen(&window);
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::SetWindowFullscreen => {
                let focus = self.niri.layout.focus().map(|m| m.id());
                if let Some(window) = focus {
                    self.niri.layout.set_fullscreen(&window, true);
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::SetWindowFullscreenById(id) => {
                let id = MappedId::specific(id);
                if let Some(window) = self.niri.find_mapped_id(id) {
                    self.niri.layout.set_fullscreen(&window, true);
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::UnsetWindowFullscreen => {
                let focus = self.niri.layout.focus().map(|m| m.id());
                if let Some(window) = focus {
                    self.niri.layout.set_fullscreen(&window, false);
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::UnsetWindowFullscreenById(id) => {
                let id = MappedId::specific(id);
                if let Some(window) = self.niri.find_mapped_id(id) {
                    self.niri.layout.set_fullscreen(&window, false);
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::SetWindowedFullscreen => {
                let focus = self.niri.layout.focus().map(|m| m.id());
                if let Some(window) = focus {
                    self.niri.layout.set_windowed_fullscreen(&window, true);
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::SetWindowedFullscreenById(id) => {
                let id = MappedId::specific(id);
                if let Some(window) = self.niri.find_mapped_id(id) {
                    self.niri.layout.set_windowed_fullscreen(&window, true);
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::UnsetWindowedFullscreen => {
                let focus = self.niri.layout.focus().map(|m| m.id());
                if let Some(window) = focus {
                    self.niri.layout.set_windowed_fullscreen(&window, false);
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::UnsetWindowedFullscreenById(id) => {
                let id = MappedId::specific(id);
                if let Some(window) = self.niri.find_mapped_id(id) {
                    self.niri.layout.set_windowed_fullscreen(&window, false);
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::SetWindowMaximizedToEdges => {
                let focus = self.niri.layout.focus().map(|m| m.id());
                if let Some(window) = focus {
                    self.niri.layout.set_maximized(&window, true);
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::SetWindowMaximizedToEdgesById(id) => {
                let id = MappedId::specific(id);
                if let Some(window) = self.niri.find_mapped_id(id) {
                    self.niri.layout.set_maximized(&window, true);
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::UnsetWindowMaximizedToEdges => {
                let focus = self.niri.layout.focus().map(|m| m.id());
                if let Some(window) = focus {
                    self.niri.layout.set_maximized(&window, false);
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::UnsetWindowMaximizedToEdgesById(id) => {
                let id = MappedId::specific(id);
                if let Some(window) = self.niri.find_mapped_id(id) {
                    self.niri.layout.set_maximized(&window, false);
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::FocusWindow(id) => {
                let window = self.niri.layout.windows().find(|(_, m)| m.id().get() == id);
                let window = window.map(|(_, m)| m.id());
                if let Some(window) = window {
                    self.focus_mapped(window);
                }
            }
            Action::FocusWindowInColumn(index) => {
                self.niri.layout.focus_window_in_column(index);
                self.maybe_warp_cursor_to_focus();
                self.niri.layer_shell_on_demand_focus = None;
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::FocusWindowPrevious(scope, filter) => {
                let layout = &self.niri.layout;
                let current = layout.focus();
                let app_id =
                    |win: &Mapped| with_toplevel_role(win.toplevel(), |role| role.app_id.clone());

                let current_app_id = current
                    .filter(|_| filter == MruFilter::AppId)
                    .and_then(app_id);

                if let Some(window) = layout
                    .windows()
                    .filter(|(_, win)| Some(win.id()) != current.map(|win| win.id()))
                    .filter(|(mon, win)| match scope {
                        MruScope::All => true,
                        MruScope::Output => mon.map(|mon| mon.output()) == layout.active_output(),
                        MruScope::Workspace => layout
                            .active_workspace()
                            .is_some_and(|ws| ws.has_window(&win.id())),
                    })
                    .filter(|(_, win)| {
                        current_app_id
                            .as_ref()
                            .is_none_or(|current| app_id(win).as_ref() == Some(current))
                    })
                    .max_by_key(|(_, win)| win.get_focus_timestamp())
                    .map(|(_, win)| win.id())
                {
                    // Commit current focus so repeated focus-window-previous works as expected.
                    self.niri.mru_apply_keyboard_commit();

                    self.focus_mapped(window);
                }
            }
            Action::FocusPanelNext => {
                self.niri.focus_panel(true);
            }
            Action::FocusPanelPrevious => {
                self.niri.focus_panel(false);
            }
            Action::SwitchLayout(action) => {
                let keyboard = &self.niri.seat.get_keyboard().unwrap();
                keyboard.with_xkb_state(self, |mut state| match action {
                    LayoutSwitchTarget::Next => state.cycle_next_layout(),
                    LayoutSwitchTarget::Prev => state.cycle_prev_layout(),
                    LayoutSwitchTarget::Index(layout) => {
                        let num_layouts = state.xkb().lock().unwrap().layouts().count();
                        if usize::from(layout) >= num_layouts {
                            warn!("requested layout doesn't exist")
                        } else {
                            state.set_layout(Layout(layout.into()))
                        }
                    }
                });
            }
            Action::MoveColumnLeft(focus) => {
                if self.niri.screenshot_ui.is_open() {
                    self.niri.screenshot_ui.move_left();
                } else {
                    self.niri.layout.move_left(focus);
                    self.maybe_warp_cursor_to_focus();
                }

                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::MoveColumnRight(focus) => {
                if self.niri.screenshot_ui.is_open() {
                    self.niri.screenshot_ui.move_right();
                } else {
                    self.niri.layout.move_right(focus);
                    self.maybe_warp_cursor_to_focus();
                }

                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::MoveColumnToFirst(focus) => {
                self.niri.layout.move_column_to_first(focus);
                self.maybe_warp_cursor_to_focus();
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::MoveColumnToLast(focus) => {
                self.niri.layout.move_column_to_last(focus);
                self.maybe_warp_cursor_to_focus();
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::MoveColumnLeftOrToMonitorLeft => {
                if self.niri.screenshot_ui.is_open() {
                    self.niri.screenshot_ui.move_left();
                } else if let Some(output) = self.niri.output_left() {
                    if self.niri.layout.move_column_left_or_to_output(&output)
                        && !self.maybe_warp_cursor_to_focus_centered()
                    {
                        self.move_cursor_to_output(&output);
                    } else {
                        self.maybe_warp_cursor_to_focus();
                    }
                } else {
                    self.niri.layout.move_left(true);
                    self.maybe_warp_cursor_to_focus();
                }

                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::MoveColumnRightOrToMonitorRight => {
                if self.niri.screenshot_ui.is_open() {
                    self.niri.screenshot_ui.move_right();
                } else if let Some(output) = self.niri.output_right() {
                    if self.niri.layout.move_column_right_or_to_output(&output)
                        && !self.maybe_warp_cursor_to_focus_centered()
                    {
                        self.move_cursor_to_output(&output);
                    } else {
                        self.maybe_warp_cursor_to_focus();
                    }
                } else {
                    self.niri.layout.move_right(true);
                    self.maybe_warp_cursor_to_focus();
                }

                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::MoveWindowDown(focus) => {
                if self.niri.screenshot_ui.is_open() {
                    self.niri.screenshot_ui.move_down();
                } else {
                    self.niri.layout.move_down(focus);
                    self.maybe_warp_cursor_to_focus();
                }

                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::MoveWindowUp(focus) => {
                if self.niri.screenshot_ui.is_open() {
                    self.niri.screenshot_ui.move_up();
                } else {
                    self.niri.layout.move_up(focus);
                    self.maybe_warp_cursor_to_focus();
                }

                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::MoveWindowDownOrToWorkspaceDown => {
                if self.niri.screenshot_ui.is_open() {
                    self.niri.screenshot_ui.move_down();
                } else {
                    self.niri.layout.move_down_or_to_workspace_down();
                    self.maybe_warp_cursor_to_focus();
                }
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::MoveWindowUpOrToWorkspaceUp => {
                if self.niri.screenshot_ui.is_open() {
                    self.niri.screenshot_ui.move_up();
                } else {
                    self.niri.layout.move_up_or_to_workspace_up();
                    self.maybe_warp_cursor_to_focus();
                }
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::ConsumeOrExpelWindowLeft => {
                self.niri.layout.consume_or_expel_window_left(None);
                self.maybe_warp_cursor_to_focus();
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::ConsumeOrExpelWindowLeftById(id) => {
                let window = self.niri.layout.windows().find(|(_, m)| m.id().get() == id);
                let window = window.map(|(_, m)| m.id());
                if let Some(window) = window {
                    self.niri.layout.consume_or_expel_window_left(Some(&window));
                    self.maybe_warp_cursor_to_focus();
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::ConsumeOrExpelWindowRight => {
                self.niri.layout.consume_or_expel_window_right(None);
                self.maybe_warp_cursor_to_focus();
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::ConsumeOrExpelWindowRightById(id) => {
                let window = self.niri.layout.windows().find(|(_, m)| m.id().get() == id);
                let window = window.map(|(_, m)| m.id());
                if let Some(window) = window {
                    self.niri
                        .layout
                        .consume_or_expel_window_right(Some(&window));
                    self.maybe_warp_cursor_to_focus();
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::FocusColumnLeft => {
                self.niri.layout.focus_left();
                self.maybe_warp_cursor_to_focus();
                self.niri.layer_shell_on_demand_focus = None;
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::FocusColumnLeftUnderMouse => {
                if let Some((output, ws)) = self.niri.workspace_under_cursor(true) {
                    let ws_id = ws.id();
                    let ws = {
                        let mut workspaces = self.niri.layout.workspaces_mut();
                        workspaces.find(|ws| ws.id() == ws_id).unwrap()
                    };
                    ws.focus_left();
                    self.maybe_warp_cursor_to_focus();
                    self.niri.layer_shell_on_demand_focus = None;
                    self.niri.queue_redraw(&output);
                }
            }
            Action::FocusColumnRight => {
                self.niri.layout.focus_right();
                self.maybe_warp_cursor_to_focus();
                self.niri.layer_shell_on_demand_focus = None;
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::FocusColumnRightUnderMouse => {
                if let Some((output, ws)) = self.niri.workspace_under_cursor(true) {
                    let ws_id = ws.id();
                    let ws = {
                        let mut workspaces = self.niri.layout.workspaces_mut();
                        workspaces.find(|ws| ws.id() == ws_id).unwrap()
                    };
                    ws.focus_right();
                    self.maybe_warp_cursor_to_focus();
                    self.niri.layer_shell_on_demand_focus = None;
                    self.niri.queue_redraw(&output);
                }
            }
            Action::FocusColumnFirst => {
                self.niri.layout.focus_column_first();
                self.maybe_warp_cursor_to_focus();
                self.niri.layer_shell_on_demand_focus = None;
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::FocusColumnLast => {
                self.niri.layout.focus_column_last();
                self.maybe_warp_cursor_to_focus();
                self.niri.layer_shell_on_demand_focus = None;
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::FocusColumnRightOrFirst => {
                self.niri.layout.focus_column_right_or_first();
                self.maybe_warp_cursor_to_focus();
                self.niri.layer_shell_on_demand_focus = None;
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::FocusColumnLeftOrLast => {
                self.niri.layout.focus_column_left_or_last();
                self.maybe_warp_cursor_to_focus();
                self.niri.layer_shell_on_demand_focus = None;
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::FocusColumn(index) => {
                self.niri.layout.focus_column(index);
                self.maybe_warp_cursor_to_focus();
                self.niri.layer_shell_on_demand_focus = None;
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::FocusWindowOrMonitorUp => {
                if let Some(output) = self.niri.output_up() {
                    if self.niri.layout.focus_window_up_or_output(&output)
                        && !self.maybe_warp_cursor_to_focus_centered()
                    {
                        self.move_cursor_to_output(&output);
                    } else {
                        self.maybe_warp_cursor_to_focus();
                    }
                } else {
                    self.niri.layout.focus_up();
                    self.maybe_warp_cursor_to_focus();
                }
                self.niri.layer_shell_on_demand_focus = None;

                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::FocusWindowOrMonitorDown => {
                if let Some(output) = self.niri.output_down() {
                    if self.niri.layout.focus_window_down_or_output(&output)
                        && !self.maybe_warp_cursor_to_focus_centered()
                    {
                        self.move_cursor_to_output(&output);
                    } else {
                        self.maybe_warp_cursor_to_focus();
                    }
                } else {
                    self.niri.layout.focus_down();
                    self.maybe_warp_cursor_to_focus();
                }
                self.niri.layer_shell_on_demand_focus = None;

                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::FocusColumnOrMonitorLeft => {
                if let Some(output) = self.niri.output_left() {
                    if self.niri.layout.focus_column_left_or_output(&output)
                        && !self.maybe_warp_cursor_to_focus_centered()
                    {
                        self.move_cursor_to_output(&output);
                    } else {
                        self.maybe_warp_cursor_to_focus();
                    }
                } else {
                    self.niri.layout.focus_left();
                    self.maybe_warp_cursor_to_focus();
                }
                self.niri.layer_shell_on_demand_focus = None;

                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::FocusColumnOrMonitorRight => {
                if let Some(output) = self.niri.output_right() {
                    if self.niri.layout.focus_column_right_or_output(&output)
                        && !self.maybe_warp_cursor_to_focus_centered()
                    {
                        self.move_cursor_to_output(&output);
                    } else {
                        self.maybe_warp_cursor_to_focus();
                    }
                } else {
                    self.niri.layout.focus_right();
                    self.maybe_warp_cursor_to_focus();
                }
                self.niri.layer_shell_on_demand_focus = None;

                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::FocusWindowDown => {
                self.niri.layout.focus_down();
                self.maybe_warp_cursor_to_focus();
                self.niri.layer_shell_on_demand_focus = None;
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::FocusWindowUp => {
                self.niri.layout.focus_up();
                self.maybe_warp_cursor_to_focus();
                self.niri.layer_shell_on_demand_focus = None;
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::FocusWindowDownOrColumnLeft => {
                self.niri.layout.focus_down_or_left();
                self.maybe_warp_cursor_to_focus();
                self.niri.layer_shell_on_demand_focus = None;
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::FocusWindowDownOrColumnRight => {
                self.niri.layout.focus_down_or_right();
                self.maybe_warp_cursor_to_focus();
                self.niri.layer_shell_on_demand_focus = None;
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::FocusWindowUpOrColumnLeft => {
                self.niri.layout.focus_up_or_left();
                self.maybe_warp_cursor_to_focus();
                self.niri.layer_shell_on_demand_focus = None;
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::FocusWindowUpOrColumnRight => {
                self.niri.layout.focus_up_or_right();
                self.maybe_warp_cursor_to_focus();
                self.niri.layer_shell_on_demand_focus = None;
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::FocusWindowOrWorkspaceDown => {
                self.niri.layout.focus_window_or_workspace_down();
                self.maybe_warp_cursor_to_focus();
                self.niri.layer_shell_on_demand_focus = None;
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::FocusWindowOrWorkspaceUp => {
                self.niri.layout.focus_window_or_workspace_up();
                self.maybe_warp_cursor_to_focus();
                self.niri.layer_shell_on_demand_focus = None;
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::FocusWindowTop => {
                self.niri.layout.focus_window_top();
                self.maybe_warp_cursor_to_focus();
                self.niri.layer_shell_on_demand_focus = None;
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::FocusWindowBottom => {
                self.niri.layout.focus_window_bottom();
                self.maybe_warp_cursor_to_focus();
                self.niri.layer_shell_on_demand_focus = None;
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::FocusWindowDownOrTop => {
                self.niri.layout.focus_window_down_or_top();
                self.maybe_warp_cursor_to_focus();
                self.niri.layer_shell_on_demand_focus = None;
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::FocusWindowUpOrBottom => {
                self.niri.layout.focus_window_up_or_bottom();
                self.maybe_warp_cursor_to_focus();
                self.niri.layer_shell_on_demand_focus = None;
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::MoveWindowToWorkspaceDown(focus) => {
                self.niri.layout.move_to_workspace_down(focus);
                self.maybe_warp_cursor_to_focus();
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::MoveWindowToWorkspaceUp(focus) => {
                self.niri.layout.move_to_workspace_up(focus);
                self.maybe_warp_cursor_to_focus();
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::MoveWindowToWorkspace(reference, focus) => {
                let Some((output, index)) = self.niri.resolve_workspace_reference(reference) else {
                    return;
                };

                let activate = if focus {
                    ActivateWindow::Smart
                } else {
                    ActivateWindow::No
                };

                if let Some(output) = output {
                    self.niri
                        .layout
                        .move_to_output(None, &output, Some(index), activate);

                    if focus {
                        if !self.maybe_warp_cursor_to_focus_centered() {
                            self.move_cursor_to_output(&output);
                        }
                    } else {
                        self.maybe_warp_cursor_to_focus();
                    }
                } else {
                    self.niri.layout.move_to_workspace(None, index, activate);
                    self.maybe_warp_cursor_to_focus();
                }

                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::MoveWindowToWorkspaceById {
                window_id: id,
                reference,
                focus,
            } => {
                let window = self.niri.layout.windows().find(|(_, m)| m.id().get() == id);
                let window = window.map(|(_, m)| m.id());
                if let Some(window) = window {
                    if let Some((output, index)) =
                        self.niri.find_output_and_workspace_index(reference)
                    {
                        let target_was_active = self
                            .niri
                            .layout
                            .active_output()
                            .is_some_and(|active| output.as_ref() == Some(active));

                        let activate = if focus {
                            ActivateWindow::Smart
                        } else {
                            ActivateWindow::No
                        };

                        if let Some(output) = output {
                            self.niri.layout.move_to_output(
                                Some(&window),
                                &output,
                                Some(index),
                                activate,
                            );

                            // If the active output changed (window was moved and focused).
                            #[allow(clippy::collapsible_if)]
                            if !target_was_active
                                && self.niri.layout.active_output() == Some(&output)
                            {
                                if !self.maybe_warp_cursor_to_focus_centered() {
                                    self.move_cursor_to_output(&output);
                                }
                            }
                        } else {
                            self.niri
                                .layout
                                .move_to_workspace(Some(&window), index, activate);

                            // If we focused the target window.
                            let new_focus = self.niri.layout.focus();
                            if new_focus.is_some_and(|win| win.id() == window) {
                                self.maybe_warp_cursor_to_focus();
                            }
                        }

                        // FIXME: granular
                        self.niri.queue_redraw_all();
                    }
                }
            }
            Action::MoveWindowToNewWorkspaceBelow(reference, focus) => {
                self.move_window_to_new_workspace(reference, true, focus);
            }
            Action::MoveWindowToNewWorkspaceAbove(reference, focus) => {
                self.move_window_to_new_workspace(reference, false, focus);
            }
            Action::MoveColumnToNewWorkspaceBelow(reference, focus) => {
                self.move_column_to_new_workspace(reference, true, focus);
            }
            Action::MoveColumnToNewWorkspaceAbove(reference, focus) => {
                self.move_column_to_new_workspace(reference, false, focus);
            }
            Action::MoveColumnToWorkspaceDown(focus) => {
                self.niri.layout.move_column_to_workspace_down(focus);
                self.maybe_warp_cursor_to_focus();
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::MoveColumnToWorkspaceUp(focus) => {
                self.niri.layout.move_column_to_workspace_up(focus);
                self.maybe_warp_cursor_to_focus();
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::MoveColumnToWorkspace(reference, focus) => {
                let Some((output, index)) = self.niri.resolve_workspace_reference(reference) else {
                    return;
                };

                if let Some(output) = output {
                    self.niri
                        .layout
                        .move_column_to_output(&output, Some(index), focus);
                    if focus && !self.maybe_warp_cursor_to_focus_centered() {
                        self.move_cursor_to_output(&output);
                    }
                } else {
                    self.niri.layout.move_column_to_workspace(index, focus);
                    if focus {
                        self.maybe_warp_cursor_to_focus();
                    }
                }

                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::MoveColumnToIndex(idx, focus) => {
                self.niri.layout.move_column_to_index(idx, focus);
                self.maybe_warp_cursor_to_focus();
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::FocusWorkspaceDown(skip_animation) => {
                self.niri.layout.switch_workspace_down(!skip_animation);
                self.maybe_warp_cursor_to_focus();
                self.niri.layer_shell_on_demand_focus = None;
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::FocusWorkspaceDownUnderMouse => {
                if let Some(output) = self.niri.output_under_cursor() {
                    if let Some(mon) = self.niri.layout.monitor_for_output_mut(&output) {
                        mon.switch_workspace_down(true);
                        self.maybe_warp_cursor_to_focus();
                        self.niri.layer_shell_on_demand_focus = None;
                        self.niri.queue_redraw(&output);
                    }
                }
            }
            Action::FocusWorkspaceUp(skip_animation) => {
                self.niri.layout.switch_workspace_up(!skip_animation);
                self.maybe_warp_cursor_to_focus();
                self.niri.layer_shell_on_demand_focus = None;
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::FocusWorkspaceUpUnderMouse => {
                if let Some(output) = self.niri.output_under_cursor() {
                    if let Some(mon) = self.niri.layout.monitor_for_output_mut(&output) {
                        mon.switch_workspace_up(true);
                        self.maybe_warp_cursor_to_focus();
                        self.niri.layer_shell_on_demand_focus = None;
                        self.niri.queue_redraw(&output);
                    }
                }
            }
            Action::FocusWorkspace(reference, skip_animation) => {
                let animate = !skip_animation;
                let Some((output, index)) = self.niri.resolve_workspace_reference(reference) else {
                    return;
                };

                if let Some(output) = output {
                    self.niri.layout.focus_output(&output);
                    self.niri.layout.switch_workspace(index, animate);
                    if !self.maybe_warp_cursor_to_focus_centered() {
                        self.move_cursor_to_output(&output);
                    }
                } else {
                    let config = &self.niri.config;
                    if config.borrow().input.workspace_auto_back_and_forth {
                        self.niri
                            .layout
                            .switch_workspace_auto_back_and_forth(index, animate);
                    } else {
                        self.niri.layout.switch_workspace(index, animate);
                    }
                    self.maybe_warp_cursor_to_focus();
                }
                self.niri.layer_shell_on_demand_focus = None;

                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::FocusWorkspacePrevious(skip_animation) => {
                self.niri.layout.switch_workspace_previous(!skip_animation);
                self.maybe_warp_cursor_to_focus();
                self.niri.layer_shell_on_demand_focus = None;
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::MoveWorkspaceDown => {
                self.niri.layout.move_workspace_down();
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::MoveWorkspaceUp => {
                self.niri.layout.move_workspace_up();
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::MoveWorkspaceToIndex(new_idx) => {
                let new_idx = new_idx.saturating_sub(1);
                self.niri.layout.move_workspace_to_idx(None, new_idx);
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::MoveWorkspaceToIndexByRef { new_idx, reference } => {
                if let Some(res) = self.niri.find_output_and_workspace_index(reference) {
                    let new_idx = new_idx.saturating_sub(1);
                    self.niri.layout.move_workspace_to_idx(Some(res), new_idx);
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::SetWorkspaceName(name) => {
                self.niri.layout.set_workspace_name(name, None);
            }
            Action::SetWorkspaceNameByRef { name, reference } => {
                self.niri.layout.set_workspace_name(name, Some(reference));
            }
            Action::UnsetWorkspaceName => {
                self.niri.layout.unset_workspace_name(None);
            }
            Action::UnsetWorkSpaceNameByRef(reference) => {
                self.niri.layout.unset_workspace_name(Some(reference));
            }
            Action::ConsumeWindowIntoColumn => {
                self.niri.layout.consume_into_column();
                // This does not cause immediate focus or window size change, so warping mouse to
                // focus won't do anything here.
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::ExpelWindowFromColumn => {
                self.niri.layout.expel_from_column();
                self.maybe_warp_cursor_to_focus();
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::SwapWindowRight(focus) => {
                self.niri
                    .layout
                    .swap_window_in_direction(ScrollDirection::Right, focus);
                self.maybe_warp_cursor_to_focus();
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::SwapWindowLeft(focus) => {
                self.niri
                    .layout
                    .swap_window_in_direction(ScrollDirection::Left, focus);
                self.maybe_warp_cursor_to_focus();
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::ToggleColumnTabbedDisplay => {
                self.niri.layout.toggle_column_tabbed_display();
                self.maybe_warp_cursor_to_focus();
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::SetColumnDisplay(display) => {
                self.niri.layout.set_column_display(display);
                self.maybe_warp_cursor_to_focus();
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::SwitchPresetColumnWidth => {
                self.niri.layout.toggle_width(true);
            }
            Action::SwitchPresetColumnWidthBack => {
                self.niri.layout.toggle_width(false);
            }
            Action::SwitchPresetWindowWidth => {
                self.niri.layout.toggle_window_width(None, true);
            }
            Action::SwitchPresetWindowWidthBack => {
                self.niri.layout.toggle_window_width(None, false);
            }
            Action::SwitchPresetWindowWidthById(id) => {
                let window = self.niri.layout.windows().find(|(_, m)| m.id().get() == id);
                let window = window.map(|(_, m)| m.id());
                if let Some(window) = window {
                    self.niri.layout.toggle_window_width(Some(&window), true);
                }
            }
            Action::SwitchPresetWindowWidthBackById(id) => {
                let window = self.niri.layout.windows().find(|(_, m)| m.id().get() == id);
                let window = window.map(|(_, m)| m.id());
                if let Some(window) = window {
                    self.niri.layout.toggle_window_width(Some(&window), false);
                }
            }
            Action::SwitchPresetWindowHeight => {
                self.niri.layout.toggle_window_height(None, true);
            }
            Action::SwitchPresetWindowHeightBack => {
                self.niri.layout.toggle_window_height(None, false);
            }
            Action::SwitchPresetWindowHeightById(id) => {
                let window = self.niri.layout.windows().find(|(_, m)| m.id().get() == id);
                let window = window.map(|(_, m)| m.id());
                if let Some(window) = window {
                    self.niri.layout.toggle_window_height(Some(&window), true);
                }
            }
            Action::SwitchPresetWindowHeightBackById(id) => {
                let window = self.niri.layout.windows().find(|(_, m)| m.id().get() == id);
                let window = window.map(|(_, m)| m.id());
                if let Some(window) = window {
                    self.niri.layout.toggle_window_height(Some(&window), false);
                }
            }
            Action::CenterColumn => {
                self.niri.layout.center_column();
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::CenterWindow => {
                self.niri.layout.center_window(None);
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::CenterWindowById(id) => {
                let window = self.niri.layout.windows().find(|(_, m)| m.id().get() == id);
                let window = window.map(|(_, m)| m.id());
                if let Some(window) = window {
                    self.niri.layout.center_window(Some(&window));
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::CenterVisibleColumns => {
                self.niri.layout.center_visible_columns();
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::MaximizeColumn => {
                self.niri.layout.toggle_full_width();
            }
            Action::MaximizeWindowToEdges => {
                let focus = self.niri.layout.focus().map(|m| m.id());
                if let Some(window) = focus {
                    self.niri.layout.toggle_maximized(&window);
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::MaximizeWindowToEdgesById(id) => {
                let window = self.niri.layout.windows().find(|(_, m)| m.id().get() == id);
                let window = window.map(|(_, m)| m.id());
                if let Some(window) = window {
                    self.niri.layout.toggle_maximized(&window);
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::FocusMonitorLeft => {
                if let Some(output) = self.niri.output_left() {
                    self.niri.layout.focus_output(&output);
                    if !self.maybe_warp_cursor_to_focus_centered() {
                        self.move_cursor_to_output(&output);
                    }
                    self.niri.layer_shell_on_demand_focus = None;

                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::FocusMonitorRight => {
                if let Some(output) = self.niri.output_right() {
                    self.niri.layout.focus_output(&output);
                    if !self.maybe_warp_cursor_to_focus_centered() {
                        self.move_cursor_to_output(&output);
                    }
                    self.niri.layer_shell_on_demand_focus = None;

                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::FocusMonitorDown => {
                if let Some(output) = self.niri.output_down() {
                    self.niri.layout.focus_output(&output);
                    if !self.maybe_warp_cursor_to_focus_centered() {
                        self.move_cursor_to_output(&output);
                    }
                    self.niri.layer_shell_on_demand_focus = None;

                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::FocusMonitorUp => {
                if let Some(output) = self.niri.output_up() {
                    self.niri.layout.focus_output(&output);
                    if !self.maybe_warp_cursor_to_focus_centered() {
                        self.move_cursor_to_output(&output);
                    }
                    self.niri.layer_shell_on_demand_focus = None;

                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::FocusMonitorPrevious => {
                if let Some(output) = self.niri.output_previous() {
                    self.niri.layout.focus_output(&output);
                    if !self.maybe_warp_cursor_to_focus_centered() {
                        self.move_cursor_to_output(&output);
                    }
                    self.niri.layer_shell_on_demand_focus = None;

                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::FocusMonitorNext => {
                if let Some(output) = self.niri.output_next() {
                    self.niri.layout.focus_output(&output);
                    if !self.maybe_warp_cursor_to_focus_centered() {
                        self.move_cursor_to_output(&output);
                    }
                    self.niri.layer_shell_on_demand_focus = None;

                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::FocusMonitor(output) => {
                if let Some(output) = self.niri.output_by_name_match(&output).cloned() {
                    self.niri.layout.focus_output(&output);
                    if !self.maybe_warp_cursor_to_focus_centered() {
                        self.move_cursor_to_output(&output);
                    }
                    self.niri.layer_shell_on_demand_focus = None;

                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::MoveWindowToMonitorLeft => {
                if let Some(current_output) = self.niri.screenshot_ui.selection_output() {
                    if let Some(target_output) = self.niri.output_left_of(current_output) {
                        self.move_cursor_to_output(&target_output);
                        self.niri.screenshot_ui.move_to_output(target_output);
                        // FIXME: granular
                        self.niri.queue_redraw_all();
                    }
                } else if let Some(output) = self.niri.output_left() {
                    self.niri
                        .layout
                        .move_to_output(None, &output, None, ActivateWindow::Smart);
                    self.niri.layout.focus_output(&output);
                    if !self.maybe_warp_cursor_to_focus_centered() {
                        self.move_cursor_to_output(&output);
                    }
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::MoveWindowToMonitorRight => {
                if let Some(current_output) = self.niri.screenshot_ui.selection_output() {
                    if let Some(target_output) = self.niri.output_right_of(current_output) {
                        self.move_cursor_to_output(&target_output);
                        self.niri.screenshot_ui.move_to_output(target_output);
                        // FIXME: granular
                        self.niri.queue_redraw_all();
                    }
                } else if let Some(output) = self.niri.output_right() {
                    self.niri
                        .layout
                        .move_to_output(None, &output, None, ActivateWindow::Smart);
                    self.niri.layout.focus_output(&output);
                    if !self.maybe_warp_cursor_to_focus_centered() {
                        self.move_cursor_to_output(&output);
                    }
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::MoveWindowToMonitorDown => {
                if let Some(current_output) = self.niri.screenshot_ui.selection_output() {
                    if let Some(target_output) = self.niri.output_down_of(current_output) {
                        self.move_cursor_to_output(&target_output);
                        self.niri.screenshot_ui.move_to_output(target_output);
                        // FIXME: granular
                        self.niri.queue_redraw_all();
                    }
                } else if let Some(output) = self.niri.output_down() {
                    self.niri
                        .layout
                        .move_to_output(None, &output, None, ActivateWindow::Smart);
                    self.niri.layout.focus_output(&output);
                    if !self.maybe_warp_cursor_to_focus_centered() {
                        self.move_cursor_to_output(&output);
                    }
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::MoveWindowToMonitorUp => {
                if let Some(current_output) = self.niri.screenshot_ui.selection_output() {
                    if let Some(target_output) = self.niri.output_up_of(current_output) {
                        self.move_cursor_to_output(&target_output);
                        self.niri.screenshot_ui.move_to_output(target_output);
                        // FIXME: granular
                        self.niri.queue_redraw_all();
                    }
                } else if let Some(output) = self.niri.output_up() {
                    self.niri
                        .layout
                        .move_to_output(None, &output, None, ActivateWindow::Smart);
                    self.niri.layout.focus_output(&output);
                    if !self.maybe_warp_cursor_to_focus_centered() {
                        self.move_cursor_to_output(&output);
                    }
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::MoveWindowToMonitorPrevious => {
                if let Some(current_output) = self.niri.screenshot_ui.selection_output() {
                    if let Some(target_output) = self.niri.output_previous_of(current_output) {
                        self.move_cursor_to_output(&target_output);
                        self.niri.screenshot_ui.move_to_output(target_output);
                        // FIXME: granular
                        self.niri.queue_redraw_all();
                    }
                } else if let Some(output) = self.niri.output_previous() {
                    self.niri
                        .layout
                        .move_to_output(None, &output, None, ActivateWindow::Smart);
                    self.niri.layout.focus_output(&output);
                    if !self.maybe_warp_cursor_to_focus_centered() {
                        self.move_cursor_to_output(&output);
                    }
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::MoveWindowToMonitorNext => {
                if let Some(current_output) = self.niri.screenshot_ui.selection_output() {
                    if let Some(target_output) = self.niri.output_next_of(current_output) {
                        self.move_cursor_to_output(&target_output);
                        self.niri.screenshot_ui.move_to_output(target_output);
                        // FIXME: granular
                        self.niri.queue_redraw_all();
                    }
                } else if let Some(output) = self.niri.output_next() {
                    self.niri
                        .layout
                        .move_to_output(None, &output, None, ActivateWindow::Smart);
                    self.niri.layout.focus_output(&output);
                    if !self.maybe_warp_cursor_to_focus_centered() {
                        self.move_cursor_to_output(&output);
                    }
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::MoveWindowToMonitor(output) => {
                if let Some(output) = self.niri.output_by_name_match(&output).cloned() {
                    if self.niri.screenshot_ui.is_open() {
                        self.move_cursor_to_output(&output);
                        self.niri.screenshot_ui.move_to_output(output);
                    } else {
                        self.niri
                            .layout
                            .move_to_output(None, &output, None, ActivateWindow::Smart);
                        self.niri.layout.focus_output(&output);
                        if !self.maybe_warp_cursor_to_focus_centered() {
                            self.move_cursor_to_output(&output);
                        }
                    }
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::MoveWindowToMonitorById { id, output } => {
                if let Some(output) = self.niri.output_by_name_match(&output).cloned() {
                    let window = self.niri.layout.windows().find(|(_, m)| m.id().get() == id);
                    let window = window.map(|(_, m)| m.id());

                    if let Some(window) = window {
                        let target_was_active = self
                            .niri
                            .layout
                            .active_output()
                            .is_some_and(|active| output == *active);

                        self.niri.layout.move_to_output(
                            Some(&window),
                            &output,
                            None,
                            ActivateWindow::Smart,
                        );

                        // If the active output changed (window was moved and focused).
                        #[allow(clippy::collapsible_if)]
                        if !target_was_active && self.niri.layout.active_output() == Some(&output) {
                            if !self.maybe_warp_cursor_to_focus_centered() {
                                self.move_cursor_to_output(&output);
                            }
                        }

                        // FIXME: granular
                        self.niri.queue_redraw_all();
                    }
                }
            }
            Action::MoveColumnToMonitorLeft => {
                if let Some(current_output) = self.niri.screenshot_ui.selection_output() {
                    if let Some(target_output) = self.niri.output_left_of(current_output) {
                        self.move_cursor_to_output(&target_output);
                        self.niri.screenshot_ui.move_to_output(target_output);
                        // FIXME: granular
                        self.niri.queue_redraw_all();
                    }
                } else if let Some(output) = self.niri.output_left() {
                    self.niri.layout.move_column_to_output(&output, None, true);
                    self.niri.layout.focus_output(&output);
                    if !self.maybe_warp_cursor_to_focus_centered() {
                        self.move_cursor_to_output(&output);
                    }
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::MoveColumnToMonitorRight => {
                if let Some(current_output) = self.niri.screenshot_ui.selection_output() {
                    if let Some(target_output) = self.niri.output_right_of(current_output) {
                        self.move_cursor_to_output(&target_output);
                        self.niri.screenshot_ui.move_to_output(target_output);
                        // FIXME: granular
                        self.niri.queue_redraw_all();
                    }
                } else if let Some(output) = self.niri.output_right() {
                    self.niri.layout.move_column_to_output(&output, None, true);
                    self.niri.layout.focus_output(&output);
                    if !self.maybe_warp_cursor_to_focus_centered() {
                        self.move_cursor_to_output(&output);
                    }
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::MoveColumnToMonitorDown => {
                if let Some(current_output) = self.niri.screenshot_ui.selection_output() {
                    if let Some(target_output) = self.niri.output_down_of(current_output) {
                        self.move_cursor_to_output(&target_output);
                        self.niri.screenshot_ui.move_to_output(target_output);
                        // FIXME: granular
                        self.niri.queue_redraw_all();
                    }
                } else if let Some(output) = self.niri.output_down() {
                    self.niri.layout.move_column_to_output(&output, None, true);
                    self.niri.layout.focus_output(&output);
                    if !self.maybe_warp_cursor_to_focus_centered() {
                        self.move_cursor_to_output(&output);
                    }
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::MoveColumnToMonitorUp => {
                if let Some(current_output) = self.niri.screenshot_ui.selection_output() {
                    if let Some(target_output) = self.niri.output_up_of(current_output) {
                        self.move_cursor_to_output(&target_output);
                        self.niri.screenshot_ui.move_to_output(target_output);
                        // FIXME: granular
                        self.niri.queue_redraw_all();
                    }
                } else if let Some(output) = self.niri.output_up() {
                    self.niri.layout.move_column_to_output(&output, None, true);
                    self.niri.layout.focus_output(&output);
                    if !self.maybe_warp_cursor_to_focus_centered() {
                        self.move_cursor_to_output(&output);
                    }
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::MoveColumnToMonitorPrevious => {
                if let Some(current_output) = self.niri.screenshot_ui.selection_output() {
                    if let Some(target_output) = self.niri.output_previous_of(current_output) {
                        self.move_cursor_to_output(&target_output);
                        self.niri.screenshot_ui.move_to_output(target_output);
                        // FIXME: granular
                        self.niri.queue_redraw_all();
                    }
                } else if let Some(output) = self.niri.output_previous() {
                    self.niri.layout.move_column_to_output(&output, None, true);
                    self.niri.layout.focus_output(&output);
                    if !self.maybe_warp_cursor_to_focus_centered() {
                        self.move_cursor_to_output(&output);
                    }
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::MoveColumnToMonitorNext => {
                if let Some(current_output) = self.niri.screenshot_ui.selection_output() {
                    if let Some(target_output) = self.niri.output_next_of(current_output) {
                        self.move_cursor_to_output(&target_output);
                        self.niri.screenshot_ui.move_to_output(target_output);
                        // FIXME: granular
                        self.niri.queue_redraw_all();
                    }
                } else if let Some(output) = self.niri.output_next() {
                    self.niri.layout.move_column_to_output(&output, None, true);
                    self.niri.layout.focus_output(&output);
                    if !self.maybe_warp_cursor_to_focus_centered() {
                        self.move_cursor_to_output(&output);
                    }
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::MoveColumnToMonitor(output) => {
                if let Some(output) = self.niri.output_by_name_match(&output).cloned() {
                    if self.niri.screenshot_ui.is_open() {
                        self.move_cursor_to_output(&output);
                        self.niri.screenshot_ui.move_to_output(output);
                    } else {
                        self.niri.layout.move_column_to_output(&output, None, true);
                        self.niri.layout.focus_output(&output);
                        if !self.maybe_warp_cursor_to_focus_centered() {
                            self.move_cursor_to_output(&output);
                        }
                    }
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::SetColumnWidth(change) => {
                if self.niri.screenshot_ui.is_open() {
                    self.niri.screenshot_ui.set_width(change);

                    // FIXME: granular
                    self.niri.queue_redraw_all();
                } else {
                    self.niri.layout.set_column_width(change);
                }
            }
            Action::MoveView(change) => {
                self.niri.layout.move_view(change);
                self.niri.queue_redraw_all();
            }
            Action::ToggleWorkspaceViewFocusMode => {
                self.niri.layout.toggle_workspace_view_focus_mode();
                self.niri.queue_redraw_all();
            }
            Action::SetWindowWidth(change) => {
                if self.niri.screenshot_ui.is_open() {
                    self.niri.screenshot_ui.set_width(change);

                    // FIXME: granular
                    self.niri.queue_redraw_all();
                } else {
                    self.niri.layout.set_window_width(None, change);
                }
            }
            Action::SetWindowWidthById { id, change } => {
                let window = self.niri.layout.windows().find(|(_, m)| m.id().get() == id);
                let window = window.map(|(_, m)| m.id());
                if let Some(window) = window {
                    self.niri.layout.set_window_width(Some(&window), change);
                }
            }
            Action::SetWindowHeight(change) => {
                if self.niri.screenshot_ui.is_open() {
                    self.niri.screenshot_ui.set_height(change);

                    // FIXME: granular
                    self.niri.queue_redraw_all();
                } else {
                    self.niri.layout.set_window_height(None, change);
                }
            }
            Action::SetWindowHeightById { id, change } => {
                let window = self.niri.layout.windows().find(|(_, m)| m.id().get() == id);
                let window = window.map(|(_, m)| m.id());
                if let Some(window) = window {
                    self.niri.layout.set_window_height(Some(&window), change);
                }
            }
            Action::ResetWindowHeight => {
                self.niri.layout.reset_window_height(None);
            }
            Action::ResetWindowHeightById(id) => {
                let window = self.niri.layout.windows().find(|(_, m)| m.id().get() == id);
                let window = window.map(|(_, m)| m.id());
                if let Some(window) = window {
                    self.niri.layout.reset_window_height(Some(&window));
                }
            }
            Action::ExpandColumnToAvailableWidth => {
                self.niri.layout.expand_column_to_available_width();
            }
            Action::ShowHotkeyOverlay => {
                if self.niri.hotkey_overlay.show() {
                    self.niri.queue_redraw_all();

                    #[cfg(feature = "dbus")]
                    self.niri.a11y_announce_hotkey_overlay();
                }
            }
            Action::MoveWorkspaceToMonitorLeft => {
                if let Some(output) = self.niri.output_left() {
                    self.niri.layout.move_workspace_to_output(&output);
                    if !self.maybe_warp_cursor_to_focus_centered() {
                        self.move_cursor_to_output(&output);
                    }
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::MoveWorkspaceToMonitorRight => {
                if let Some(output) = self.niri.output_right() {
                    self.niri.layout.move_workspace_to_output(&output);
                    if !self.maybe_warp_cursor_to_focus_centered() {
                        self.move_cursor_to_output(&output);
                    }
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::MoveWorkspaceToMonitorDown => {
                if let Some(output) = self.niri.output_down() {
                    self.niri.layout.move_workspace_to_output(&output);
                    if !self.maybe_warp_cursor_to_focus_centered() {
                        self.move_cursor_to_output(&output);
                    }
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::MoveWorkspaceToMonitorUp => {
                if let Some(output) = self.niri.output_up() {
                    self.niri.layout.move_workspace_to_output(&output);
                    if !self.maybe_warp_cursor_to_focus_centered() {
                        self.move_cursor_to_output(&output);
                    }
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::MoveWorkspaceToMonitorPrevious => {
                if let Some(output) = self.niri.output_previous() {
                    self.niri.layout.move_workspace_to_output(&output);
                    if !self.maybe_warp_cursor_to_focus_centered() {
                        self.move_cursor_to_output(&output);
                    }
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::MoveWorkspaceToMonitorNext => {
                if let Some(output) = self.niri.output_next() {
                    self.niri.layout.move_workspace_to_output(&output);
                    if !self.maybe_warp_cursor_to_focus_centered() {
                        self.move_cursor_to_output(&output);
                    }
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::MoveWorkspaceToMonitor(new_output) => {
                if let Some(new_output) = self.niri.output_by_name_match(&new_output).cloned() {
                    if self.niri.layout.move_workspace_to_output(&new_output) {
                        if !self.maybe_warp_cursor_to_focus_centered() {
                            self.move_cursor_to_output(&new_output);
                        }
                        // FIXME: granular
                        self.niri.queue_redraw_all();
                    }
                }
            }
            Action::MoveWorkspaceToMonitorByRef {
                output_name,
                reference,
            } => {
                if let Some((output, old_idx)) =
                    self.niri.find_output_and_workspace_index(reference)
                {
                    if let Some(new_output) = self.niri.output_by_name_match(&output_name).cloned()
                    {
                        if self.niri.layout.move_workspace_to_output_by_id(
                            old_idx,
                            output,
                            &new_output,
                        ) {
                            if !self.maybe_warp_cursor_to_focus_centered() {
                                self.move_cursor_to_output(&new_output);
                            }
                            // FIXME: granular
                            self.niri.queue_redraw_all();
                        }
                    }
                }
            }
            Action::ToggleWindowFloating => {
                self.niri.layout.toggle_window_floating(None);
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::ToggleWindowFloatingById(id) => {
                let window = self.niri.layout.windows().find(|(_, m)| m.id().get() == id);
                let window = window.map(|(_, m)| m.id());
                if let Some(window) = window {
                    self.niri.layout.toggle_window_floating(Some(&window));
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::ToggleWindowSticky => {
                self.niri.layout.toggle_window_sticky(None);
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::ToggleWindowStickyById(id) => {
                let window = self.niri.layout.windows().find(|(_, m)| m.id().get() == id);
                let window = window.map(|(_, m)| m.id());
                if let Some(window) = window {
                    self.niri.layout.toggle_window_sticky(Some(&window));
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::MoveWindowToFloating => {
                self.niri.layout.set_window_floating(None, true);
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::MoveWindowToFloatingById(id) => {
                let window = self.niri.layout.windows().find(|(_, m)| m.id().get() == id);
                let window = window.map(|(_, m)| m.id());
                if let Some(window) = window {
                    self.niri.layout.set_window_floating(Some(&window), true);
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::MoveWindowToTiling => {
                self.niri.layout.set_window_floating(None, false);
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::MoveWindowToTilingById(id) => {
                let window = self.niri.layout.windows().find(|(_, m)| m.id().get() == id);
                let window = window.map(|(_, m)| m.id());
                if let Some(window) = window {
                    self.niri.layout.set_window_floating(Some(&window), false);
                    // FIXME: granular
                    self.niri.queue_redraw_all();
                }
            }
            Action::FocusFloating => {
                self.niri.layout.focus_floating();
                self.maybe_warp_cursor_to_focus();
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::FocusTiling => {
                self.niri.layout.focus_tiling();
                self.maybe_warp_cursor_to_focus();
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::SwitchFocusBetweenFloatingAndTiling => {
                self.niri.layout.switch_focus_floating_tiling();
                self.maybe_warp_cursor_to_focus();
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::MoveFloatingWindowById { id, x, y } => {
                let window = if let Some(id) = id {
                    let window = self.niri.layout.windows().find(|(_, m)| m.id().get() == id);
                    let window = window.map(|(_, m)| m.id());
                    if window.is_none() {
                        return;
                    }
                    window
                } else {
                    None
                };

                self.niri
                    .layout
                    .move_floating_window(window.as_ref(), x, y, true);
                // FIXME: granular
                self.niri.queue_redraw_all();
            }
            Action::ToggleWindowRuleOpacity => {
                // Use the focused window, which may be a sticky one.
                if let Some(window) = self.niri.layout.focus().map(|window| window.id()) {
                    self.toggle_ignore_opacity_window_rule(|mapped| mapped.id() == window);
                }
            }
            Action::ToggleWindowRuleOpacityById(id) => {
                self.toggle_ignore_opacity_window_rule(|mapped| mapped.id().get() == id);
            }
            Action::ToggleWindowCursorCapture => {
                let focus = self.niri.layout.focus().map(|window| window.id());
                if let Some(window) = focus {
                    self.niri.layout.with_windows_mut(|mapped, _| {
                        if mapped.id() == window {
                            mapped.toggle_cursor_capture_window_rule();
                        }
                    });
                }
            }
            Action::ToggleWindowCursorCaptureById(id) => {
                let window = self
                    .niri
                    .layout
                    .windows()
                    .find(|(_, mapped)| mapped.id().get() == id)
                    .map(|(_, mapped)| mapped.id());
                if let Some(window) = window {
                    self.niri.layout.with_windows_mut(|mapped, _| {
                        if mapped.id() == window {
                            mapped.toggle_cursor_capture_window_rule();
                        }
                    });
                }
            }
            Action::ToggleBlockOutWindow => {
                let focus = self.niri.layout.focus().map(|window| window.id());
                if let Some(window) = focus {
                    toggle_block_out_window(&mut self.niri.layout, window);
                    self.niri.queue_redraw_all();
                }
            }
            Action::ToggleBlockOutWindowById(id) => {
                let window = self
                    .niri
                    .layout
                    .windows()
                    .find(|(_, mapped)| mapped.id().get() == id)
                    .map(|(_, mapped)| mapped.id());
                if let Some(window) = window {
                    toggle_block_out_window(&mut self.niri.layout, window);
                    self.niri.queue_redraw_all();
                }
            }
            Action::ToggleBlockOut => {
                self.niri.block_out_enabled = !self.niri.block_out_enabled;
                self.niri.queue_redraw_all();
            }
            Action::SetDynamicCastWindow => {
                let id = self
                    .niri
                    .layout
                    .active_workspace()
                    .and_then(|ws| ws.active_window())
                    .map(|mapped| mapped.id().get());
                if let Some(id) = id {
                    self.set_dynamic_cast_target(CastTarget::Window { id });
                }
            }
            Action::SetDynamicCastWindowById(id) => {
                let layout = &self.niri.layout;
                if layout.windows().any(|(_, mapped)| mapped.id().get() == id) {
                    self.set_dynamic_cast_target(CastTarget::Window { id });
                }
            }
            Action::SetDynamicCastMonitor(output) => {
                let output = match output {
                    None => self.niri.layout.active_output(),
                    Some(name) => self.niri.output_by_name_match(&name),
                };
                if let Some(output) = output {
                    self.set_dynamic_cast_target(CastTarget::output(output));
                }
            }
            Action::SetDynamicCastWorkspace(reference) => {
                let target = if let Some(reference) = reference {
                    self.niri
                        .layout
                        .find_workspace_by_ref(reference)
                        .map(|ws| CastTarget::workspace(ws.id(), ws.current_output()))
                } else {
                    // Don't use active_workspace_mut() as it moves focus away from sticky windows.
                    self.niri
                        .layout
                        .active_workspace()
                        .map(|ws| CastTarget::workspace(ws.id(), ws.current_output()))
                };

                if let Some(target) = target {
                    self.set_dynamic_cast_target(target);
                }
            }
            Action::ClearDynamicCastTarget => {
                self.set_dynamic_cast_target(CastTarget::Nothing);
            }
            Action::StopCast(session_id) => {
                self.niri.stop_cast(CastSessionId::from(session_id));
            }
            Action::ToggleOverview => {
                self.niri.layout.toggle_overview();
                self.niri.queue_redraw_all();
            }
            Action::OpenOverview => {
                if self.niri.layout.open_overview() {
                    self.niri.queue_redraw_all();
                }
            }
            Action::CloseOverview => {
                if self.niri.layout.close_overview() {
                    self.niri.queue_redraw_all();
                }
            }
            Action::ToggleWindowUrgent(id) => {
                let window = self
                    .niri
                    .layout
                    .workspaces_mut()
                    .find_map(|ws| ws.windows_mut().find(|w| w.id().get() == id));
                if let Some(window) = window {
                    let urgent = window.is_urgent();
                    window.set_urgent(!urgent);
                }
                self.niri.queue_redraw_all();
            }
            Action::SetWindowUrgent(id) => {
                let window = self
                    .niri
                    .layout
                    .workspaces_mut()
                    .find_map(|ws| ws.windows_mut().find(|w| w.id().get() == id));
                if let Some(window) = window {
                    window.set_urgent(true);
                }
                self.niri.queue_redraw_all();
            }
            Action::UnsetWindowUrgent(id) => {
                let window = self
                    .niri
                    .layout
                    .workspaces_mut()
                    .find_map(|ws| ws.windows_mut().find(|w| w.id().get() == id));
                if let Some(window) = window {
                    window.set_urgent(false);
                }
                self.niri.queue_redraw_all();
            }
            Action::LoadConfigFile(path) => {
                if let Some(watcher) = &self.niri.config_file_watcher {
                    watcher.load_config(path);
                }
            }
            Action::MruConfirm => {
                self.confirm_mru();
            }
            Action::MruCancel => {
                self.niri.cancel_mru();
            }
            Action::MruAdvance {
                direction,
                scope,
                filter,
            } => {
                if self.niri.window_mru_ui.is_open() {
                    self.niri.window_mru_ui.advance(direction, filter);
                    self.niri.queue_redraw_mru_output();
                } else if self.niri.config.borrow().recent_windows.on {
                    self.niri.mru_apply_keyboard_commit();

                    let config = self.niri.config.borrow();
                    let scope = scope.unwrap_or(self.niri.window_mru_ui.scope());

                    let mut wmru = WindowMru::new(&self.niri);
                    if !wmru.is_empty() {
                        wmru.set_scope(scope);
                        if let Some(filter) = filter {
                            wmru.set_filter(filter);
                        }

                        if let Some(output) = self.niri.layout.active_output() {
                            self.niri.window_mru_ui.open(
                                self.niri.clock.clone(),
                                wmru,
                                output.clone(),
                            );

                            // Only select the *next* window if some window (which should be the
                            // first one) is already focused. If nothing is focused, keep the first
                            // window (which is logically the "previously selected" one).
                            let keep_first = direction == MruDirection::Forward
                                && self.niri.layout.focus().is_none();
                            if !keep_first {
                                self.niri.window_mru_ui.advance(direction, None);
                            }

                            drop(config);
                            self.niri.queue_redraw_all();
                        }
                    }
                }
            }
            Action::MruCloseCurrentWindow => {
                if self.niri.window_mru_ui.is_open() {
                    if let Some(id) = self.niri.window_mru_ui.current_window_id() {
                        let is_mirror = self
                            .niri
                            .layout
                            .windows()
                            .find(|(_, m)| m.id() == id)
                            .map(|(_, m)| m.is_mirror());
                        if is_mirror == Some(true) {
                            // Closing a mirror must not close the source application.
                            self.niri
                                .stop_casts_for_target(CastTarget::Window { id: id.get() });
                            self.niri.window_mru_ui.remove_window(id);
                            self.niri.layout.remove_window(&id, Transaction::new());
                            self.niri.queue_redraw_all();
                        } else if is_mirror == Some(false) {
                            if let Some(w) = self.niri.find_window_by_id(id) {
                                if let Some(tl) = w.toplevel() {
                                    tl.send_close();
                                }
                            }
                        }
                    }
                }
            }
            Action::MruFirst => {
                if self.niri.window_mru_ui.is_open() {
                    self.niri.window_mru_ui.first();
                    self.niri.queue_redraw_mru_output();
                }
            }
            Action::MruLast => {
                if self.niri.window_mru_ui.is_open() {
                    self.niri.window_mru_ui.last();
                    self.niri.queue_redraw_mru_output();
                }
            }
            Action::MruSetScope(scope) => {
                if self.niri.window_mru_ui.is_open() {
                    self.niri.window_mru_ui.set_scope(scope);
                    self.niri.queue_redraw_mru_output();
                }
            }
            Action::MruCycleScope => {
                if self.niri.window_mru_ui.is_open() {
                    self.niri.window_mru_ui.cycle_scope();
                    self.niri.queue_redraw_mru_output();
                }
            }
            Action::SetZoomLevel(level, output) => {
                if let Some(output) = self.active_zoom_output(output.as_deref()) {
                    let current_level = self.niri.layout.zoom_level_for_output(&output);
                    let Some(target_level) = self.parse_zoom_level(&level, current_level) else {
                        return;
                    };

                    let cursor_pos = self.niri.seat.get_pointer().unwrap().current_location();
                    let output_geo = self
                        .niri
                        .global_space
                        .output_geometry(&output)
                        .unwrap()
                        .to_f64();
                    let cursor_local = cursor_pos - output_geo.loc;
                    let movement_mode = self.niri.config.borrow().zoom.movement_mode;
                    let locked = self.niri.layout.zoom_locked_for_output(&output);

                    self.niri.layout.set_zoom_level(
                        &output,
                        target_level,
                        cursor_local,
                        &movement_mode,
                        locked,
                    );

                    // If the zoom is locked, we need to update the base focal point to keep the
                    // content under the cursor consistent.
                    self.niri.update_zoom_base_focal(&output, cursor_pos, None);

                    self.niri.queue_redraw(&output);
                }
            }
            Action::ToggleZoomLock(output) => {
                if let Some(output) = self.active_zoom_output(output.as_deref()) {
                    let was_locked = self.niri.layout.toggle_zoom_lock(&output);
                    if was_locked {
                        let cursor_pos = self.niri.seat.get_pointer().unwrap().current_location();
                        let output_geo = self
                            .niri
                            .global_space
                            .output_geometry(&output)
                            .unwrap()
                            .to_f64();
                        let cursor_local = cursor_pos - output_geo.loc;
                        let movement_mode = self.niri.config.borrow().zoom.movement_mode;
                        self.niri
                            .layout
                            .animate_zoom_unlock(&output, cursor_local, &movement_mode);
                        self.niri.queue_redraw(&output);
                    }
                }
            }
            Action::GlobalShortcutActivateAction(action) => {
                #[cfg(not(feature = "dbus"))]
                let _ = action;
                #[cfg(feature = "dbus")]
                {
                    let Some(shell) = self.niri.gnome_shell.as_ref() else {
                        error!(
                            "attempted to activate global shortcut {action} \
                             but gnome_shell is missing"
                        );
                        return;
                    };
                    shell.activate_action(action, time, &mut self.niri.activation_state);
                }
            }
            Action::GlobalShortcutDeactivateAction(action) => {
                #[cfg(not(feature = "dbus"))]
                let _ = action;
                #[cfg(feature = "dbus")]
                {
                    let Some(shell) = self.niri.gnome_shell.as_ref() else {
                        error!(
                            "attempted to deactivate global shortcut {action} \
                             but gnome_shell is missing"
                        );
                        return;
                    };
                    shell.deactivate_action(action, time, &mut self.niri.activation_state);
                }
            }
            Action::XxHotkeyPress(id) => {
                let serial = SERIAL_COUNTER.next_serial();
                let hotkeys = &mut self.niri.xx_hotkey_state;
                hotkeys.press(id, serial, time.millis());
            }
            Action::XxHotkeyRelease(id) => {
                let serial = SERIAL_COUNTER.next_serial();
                let hotkeys = &mut self.niri.xx_hotkey_state;
                hotkeys.release(id, serial, time.millis());
            }
            Action::ForceSendFrameCallbacks => {
                self.niri.force_send_frame_callbacks();
            }
            Action::TestAction => {
                #[cfg(test)]
                {
                    self.niri.test_action_count += 1;
                }
            }
        }
    }

    fn move_window_to_new_workspace(
        &mut self,
        reference: Option<WorkspaceReference>,
        below: bool,
        focus: bool,
    ) {
        let reference = match reference.map(|r| self.niri.resolve_workspace_reference(r)) {
            None => None,         // Use focused workspace.
            Some(None) => return, // Workspace wasn't found.
            Some(Some(r)) => Some(r),
        };
        let target_output = reference.as_ref().and_then(|(output, _)| output.clone());

        self.niri
            .layout
            .move_to_new_workspace(reference, below, focus);

        match target_output {
            Some(output) if focus => {
                if !self.maybe_warp_cursor_to_focus_centered() {
                    self.move_cursor_to_output(&output);
                }
            }
            _ => {
                self.maybe_warp_cursor_to_focus();
            }
        }

        // FIXME: granular
        self.niri.queue_redraw_all();
    }

    fn move_column_to_new_workspace(
        &mut self,
        reference: Option<WorkspaceReference>,
        below: bool,
        focus: bool,
    ) {
        let reference = match reference.map(|r| self.niri.resolve_workspace_reference(r)) {
            None => None,         // Use focused workspace.
            Some(None) => return, // Workspace wasn't found.
            Some(Some(r)) => Some(r),
        };
        let target_output = reference.as_ref().and_then(|(output, _)| output.clone());

        self.niri
            .layout
            .move_column_to_new_workspace(reference, below, focus);

        if focus {
            if let Some(output) = target_output {
                if !self.maybe_warp_cursor_to_focus_centered() {
                    self.move_cursor_to_output(&output);
                }
            } else {
                self.maybe_warp_cursor_to_focus();
            }
        }

        // FIXME: granular
        self.niri.queue_redraw_all();
    }

    pub fn maybe_clamp_to_window_grabbing_mouse(
        &self,
        pos: Point<f64, Logical>,
    ) -> Point<f64, Logical> {
        if !self.niri.keyboard_focus.is_layout() {
            return pos;
        }

        // Interactive move while it's starting, interactive resize, popups...
        // We do want to clamp while in ClickGrab though.
        let pointer = self.niri.seat.get_pointer().unwrap();
        let is_grabbed = pointer
            .with_grab(|_, grab| !grab.is::<ClickGrab<_>>() && !grab.is::<MirrorClickGrab>());
        if is_grabbed.unwrap_or(false) {
            return pos;
        }

        let Some((win, output)) = self.niri.layout.focus_with_output() else {
            return pos;
        };
        if win.rules().grab_mouse_when_focused != Some(true) {
            return pos;
        }
        if self.niri.layout.interactive_move_is_moving() {
            // The focused window is being interactively moved.
            return pos;
        }
        let Some(monitor) = self.niri.layout.monitor_for_output(output) else {
            return pos;
        };

        // This uses the final position during animations which is probably the less weird option.
        // It matches warp-mouse-to-focus and tablet map-to-focused-window.
        let Some(rect) = monitor.active_window_visual_rectangle() else {
            return pos;
        };

        // We can't clamp to full size because the check for whether a rectangle contains a point is
        // non-inclusive (i.e. point exactly at the rightmost/bottommost size coordinate is
        // outside). The window's (logical integer) size is also rounded to physical pixels
        // (potentially, upwards).
        //
        // So, subtract one physical pixel to ensure the pointer ends up inside.
        let pixel = 1. / output.current_scale().fractional_scale();
        let output_geo = self.niri.global_space.output_geometry(output).unwrap();
        let mut rect = rect;
        rect.loc += output_geo.loc.to_f64();
        rect.size.w = f64::max(0., rect.size.w - pixel);
        rect.size.h = f64::max(0., rect.size.h - pixel);

        Point::from((
            pos.x.clamp(rect.loc.x, rect.loc.x + rect.size.w),
            pos.y.clamp(rect.loc.y, rect.loc.y + rect.size.h),
        ))
    }

    fn on_pointer_motion<I: InputBackend>(&mut self, event: I::PointerMotionEvent) {
        let was_inside_hot_corner = self.niri.pointer_inside_hot_corner;
        // Any of the early returns here mean that the pointer is not inside the hot corner.
        self.niri.pointer_inside_hot_corner = false;

        // We need an output to be able to move the pointer.
        if self.niri.global_space.outputs().next().is_none() {
            return;
        }

        let serial = SERIAL_COUNTER.next_serial();

        let pointer = self.niri.seat.get_pointer().unwrap();

        let pos = pointer.current_location();

        // Get the output under the current pointer position for zoom-aware acceleration.
        let zoom_multiplier = if let Some((output, _)) = self.niri.output_under(pos) {
            1.0 / self.niri.layout.zoom_level_for_output(output)
        } else {
            1.0
        };

        // Apply zoom-aware delta scaling: at higher zoom levels, reduce pointer
        // deltas proportionally to maintain consistent visual cursor velocity.
        let delta = event.delta().upscale(Scale::from(zoom_multiplier));

        // We have an output, so we can compute the new location and focus.
        let mut new_pos = pos + delta;

        // We received an event for the regular pointer, so show it now.
        self.niri.pointer_visibility = PointerVisibility::Visible;
        self.niri.tablet_cursor_location = None;

        // Check if we have an active pointer constraint.
        //
        // FIXME: ideally this should use the pointer focus with up-to-date global location.
        let mut pointer_confined = None;
        if let Some(under) = &self.niri.pointer_contents.surface {
            // No need to check if the pointer focus surface matches, because here we're checking
            // for an already-active constraint, and the constraint is deactivated when the focused
            // surface changes.
            let pos_within_surface = pos - under.1;

            let mut pointer_locked = false;
            with_pointer_constraint(&under.0, &pointer, |constraint| {
                let Some(constraint) = constraint else { return };
                if !constraint.is_active() {
                    return;
                }

                // Constraint does not apply if not within region.
                if let Some(region) = constraint.region() {
                    if !region.contains(pos_within_surface.to_i32_round()) {
                        return;
                    }
                }

                match &*constraint {
                    PointerConstraint::Locked(_locked) => {
                        pointer_locked = true;
                    }
                    PointerConstraint::Confined(confine) => {
                        pointer_confined = Some((under.clone(), confine.region().cloned()));
                    }
                }
            });

            // If the pointer is locked, only send relative motion.
            if pointer_locked {
                pointer.relative_motion(
                    self,
                    Some(under.clone()),
                    &RelativeMotionEvent {
                        delta: event.delta(),
                        delta_unaccel: event.delta_unaccel(),
                        time: event.time(),
                    },
                );

                pointer.frame(self);

                // I guess a redraw to hide the tablet cursor could be nice? Doesn't matter too
                // much here I think.
                return;
            }
        }

        // Warp pointer across the screen during the spatial movement grabs.
        let spatial_grab = pointer.with_grab(|_, grab| {
            let grab = grab.as_any();
            if let Some(grab) = grab.downcast_ref::<SpatialMovementGrab>() {
                if let Some(output) = grab.view_offset_output() {
                    return Some((output.clone(), true));
                } else if let Some(output) = grab.workspace_switch_output() {
                    return Some((output.clone(), false));
                }
            } else if let Some(grab) = grab.downcast_ref::<MoveGrab>() {
                if let Some(output) = grab.view_offset_output() {
                    return Some((output.clone(), true));
                }
            }
            None
        });
        if let Some((output, horizontal)) = spatial_grab.flatten() {
            if let Some(geo) = self.niri.global_space.output_geometry(&output) {
                let geo = geo.to_f64();
                if horizontal {
                    new_pos.x = (new_pos.x - geo.loc.x).rem_euclid(geo.size.w) + geo.loc.x;
                    new_pos.y = new_pos.y.clamp(geo.loc.y, geo.loc.y + geo.size.h - 1.);
                } else {
                    new_pos.x = new_pos.x.clamp(geo.loc.x, geo.loc.x + geo.size.w - 1.);
                    new_pos.y = (new_pos.y - geo.loc.y).rem_euclid(geo.size.h) + geo.loc.y;
                }
            }
        }

        match self.niri.global_space.output_under(new_pos).next() {
            None => {
                // We ended up outside the outputs and need to clip the movement.
                if let Some(output) = self.niri.global_space.output_under(pos).next() {
                    // The pointer was previously on some output. Clip the movement against its
                    // boundaries.
                    let geom = self.niri.global_space.output_geometry(output).unwrap();
                    new_pos.x = new_pos
                        .x
                        .clamp(geom.loc.x as f64, (geom.loc.x + geom.size.w - 1) as f64);
                    new_pos.y = new_pos
                        .y
                        .clamp(geom.loc.y as f64, (geom.loc.y + geom.size.h - 1) as f64);
                } else {
                    // The pointer was not on any output in the first place. Find one for it.
                    // Let's do the simple thing and just put it on the first output.
                    let output = self.niri.global_space.outputs().next().unwrap();
                    let geom = self.niri.global_space.output_geometry(output).unwrap();
                    new_pos = center(geom).to_f64();
                }
            }
            Some(output) => {
                if self.niri.layout.zoom_locked_for_output(output)
                    && self.niri.layout.zoom_is_active_for_output(output)
                {
                    let output_geometry = self
                        .niri
                        .global_space
                        .output_geometry(output)
                        .unwrap()
                        .to_f64();
                    if let Some(clamped) = self.niri.layout.zoom_clamp_to_viewport_for_output(
                        output,
                        new_pos,
                        output_geometry,
                    ) {
                        new_pos = clamped;
                    }
                }
            }
        }

        // Do this before moving the zoomed view, so that the view follows the clamped position.
        new_pos = self.maybe_clamp_to_window_grabbing_mouse(new_pos);

        // Handle cursor and focal center movement across outputs with different zoom levels or
        // locked zoom. Do this before hit-testing so that the contents under the cursor and the
        // location sent to clients match where the cursor is displayed.
        if let Some((new_out, _)) = self.niri.output_under(new_pos) {
            let new_out = new_out.clone();
            self.niri
                .update_zoom_base_focal(&new_out, new_pos, Some(pos));
            new_pos = self.niri.effective_cursor_pos(new_pos);
        }

        if let Some(output) = self.niri.screenshot_ui.selection_output() {
            let geom = self.niri.global_space.output_geometry(output).unwrap();
            let point = (new_pos - geom.loc.to_f64())
                .to_physical(output.current_scale().fractional_scale())
                .to_i32_round::<i32>();

            self.niri.screenshot_ui.pointer_motion(point, None);
        }

        if let Some(mru_output) = self.niri.window_mru_ui.output() {
            if let Some((output, _)) = self.niri.output_under(new_pos) {
                if mru_output == output {
                    // The MRU UI is not zoomed, so it needs the on-screen cursor position.
                    let pos_on_screen = self.niri.cursor_screen_pos_within_output(output, new_pos);
                    self.niri.window_mru_ui.pointer_motion(pos_on_screen);
                }
            }
        }

        let source_window_captures_cursor = self
            .niri
            .pointer_contents
            .window
            .as_ref()
            .and_then(|(window, _)| self.niri.layout.window_captures_cursor(window));
        let under = self.niri.contents_under(new_pos);

        // Handle confined pointer.
        if let Some((focus_surface, region)) = pointer_confined {
            let stays_on_focused_surface =
                Some(&focus_surface.0) == under.surface.as_ref().map(|(s, _)| s);
            let stays_within_region = match region {
                Some(region) => {
                    let new_pos_within_surface = new_pos - focus_surface.1;
                    region.contains(new_pos_within_surface.to_i32_round())
                }
                None => true,
            };

            if confined_pointer_move_should_be_prevented(
                source_window_captures_cursor,
                stays_on_focused_surface,
                stays_within_region,
            ) {
                // The cursor stays in place, so keep it in the zoomed view.
                if let Some((output, _)) = self.niri.output_under(pos) {
                    let output = output.clone();
                    self.niri
                        .update_zoom_base_focal(&output, pos, Some(new_pos));
                }

                pointer.relative_motion(
                    self,
                    Some(focus_surface),
                    &RelativeMotionEvent {
                        delta: event.delta(),
                        delta_unaccel: event.delta_unaccel(),
                        time: event.time(),
                    },
                );

                pointer.frame(self);

                return;
            }
        }

        if !pointer.is_grabbed() {
            self.niri.handle_focus_follows_mouse(pos, &under);
        }

        self.niri.pointer_contents.clone_from(&under);

        pointer.motion(
            self,
            under.surface.clone(),
            &MotionEvent {
                location: new_pos,
                serial,
                time: event.time(),
            },
        );

        pointer.relative_motion(
            self,
            under.surface,
            &RelativeMotionEvent {
                delta: event.delta(),
                delta_unaccel: event.delta_unaccel(),
                time: event.time(),
            },
        );

        pointer.frame(self);

        // contents_under() will return no surface when the hot corner should trigger, so
        // pointer.motion() will set the current focus to None.
        if under.hot_corner && pointer.current_focus().is_none() {
            if !was_inside_hot_corner
                && pointer
                    .with_grab(|_, grab| grab_allows_hot_corner(grab))
                    .unwrap_or(true)
            {
                self.niri.layout.toggle_overview();
            }
            self.niri.pointer_inside_hot_corner = true;
        }

        // Activate a new confinement if necessary.
        self.niri.maybe_activate_pointer_constraint();

        // Inform the layout of an ongoing DnD operation.
        let is_dnd_grab = pointer
            .with_grab(|_, grab| Self::is_dnd_grab(grab.as_any()))
            .unwrap_or(false);
        if is_dnd_grab {
            if let Some((output, pos_within_output)) = self.niri.output_under(new_pos) {
                let output = output.clone();
                self.niri.layout.dnd_update(output, pos_within_output);
            }
        }

        if let Some(output) = self.niri.screenshot_ui.selection_output() {
            let point = self.screenshot_ui_point_on_output(output, new_pos);
            self.niri.screenshot_ui.pointer_motion(point, None);
        }
        // Notify a11y.
        #[cfg(feature = "dbus")]
        self.a11y_notify_pointer_motion();

        // Redraw to update the cursor position.
        // FIXME: redraw only outputs overlapping the cursor.
        self.niri.queue_redraw_all();
    }

    fn on_pointer_motion_absolute<I: InputBackend>(
        &mut self,
        event: I::PointerMotionAbsoluteEvent,
    ) {
        let was_inside_hot_corner = self.niri.pointer_inside_hot_corner;
        // Any of the early returns here mean that the pointer is not inside the hot corner.
        self.niri.pointer_inside_hot_corner = false;

        let Some(pos) = self.compute_absolute_location(&event, None).or_else(|| {
            self.global_bounding_rectangle().map(|output_geo| {
                event.position_transformed(output_geo.size) + output_geo.loc.to_f64()
            })
        }) else {
            return;
        };
        let pos = self.map_absolute_position_to_zoom(pos);

        // Move the zoom focal point before hit-testing so that the contents under the cursor
        // match where the cursor is displayed.
        if let Some((output, _)) = self.niri.output_under(pos) {
            let output = output.clone();
            self.niri.update_zoom_base_focal(&output, pos, None);
        }

        let serial = SERIAL_COUNTER.next_serial();

        let pointer = self.niri.seat.get_pointer().unwrap();

        if let Some(output) = self.niri.screenshot_ui.selection_output() {
            let geom = self.niri.global_space.output_geometry(output).unwrap();
            let point = (pos - geom.loc.to_f64())
                .to_physical(output.current_scale().fractional_scale())
                .to_i32_round::<i32>();

            self.niri.screenshot_ui.pointer_motion(point, None);
        }

        if let Some(mru_output) = self.niri.window_mru_ui.output() {
            if let Some((output, _)) = self.niri.output_under(pos) {
                if mru_output == output {
                    let pos_on_screen = self.niri.cursor_screen_pos_within_output(output, pos);
                    self.niri.window_mru_ui.pointer_motion(pos_on_screen);
                }
            }
        }

        let under = self.niri.contents_under(pos);

        if !pointer.is_grabbed() {
            let prev_location = pointer.current_location();
            self.niri.handle_focus_follows_mouse(prev_location, &under);
        }

        self.niri.pointer_contents.clone_from(&under);

        pointer.motion(
            self,
            under.surface,
            &MotionEvent {
                location: pos,
                serial,
                time: event.time(),
            },
        );

        pointer.frame(self);

        // contents_under() will return no surface when the hot corner should trigger, so
        // pointer.motion() will set the current focus to None.
        if under.hot_corner && pointer.current_focus().is_none() {
            if !was_inside_hot_corner
                && pointer
                    .with_grab(|_, grab| grab_allows_hot_corner(grab))
                    .unwrap_or(true)
            {
                self.niri.layout.toggle_overview();
            }
            self.niri.pointer_inside_hot_corner = true;
        }

        self.niri.maybe_activate_pointer_constraint();

        // We moved the pointer, show it.
        self.niri.pointer_visibility = PointerVisibility::Visible;

        // We moved the regular pointer, so show it now.
        self.niri.tablet_cursor_location = None;

        // Inform the layout of an ongoing DnD operation.
        let is_dnd_grab = pointer
            .with_grab(|_, grab| Self::is_dnd_grab(grab.as_any()))
            .unwrap_or(false);
        if is_dnd_grab {
            if let Some((output, pos_within_output)) = self.niri.output_under(pos) {
                let output = output.clone();
                self.niri.layout.dnd_update(output, pos_within_output);
            }
        }

        if let Some(output) = self.niri.screenshot_ui.selection_output() {
            let point = self.screenshot_ui_point_on_output(output, pos);
            self.niri.screenshot_ui.pointer_motion(point, None);
        }
        // Notify a11y.
        #[cfg(feature = "dbus")]
        self.a11y_notify_pointer_motion();

        // Redraw to update the cursor position.
        // FIXME: redraw only outputs overlapping the cursor.
        self.niri.queue_redraw_all();
    }

    fn find_pointer_bind(
        &mut self,
        mod_key: ModKey,
        trigger: Trigger,
        mods: ModifiersState,
    ) -> Option<Bind> {
        let modifiers = modifiers_from_state(mods);

        let config = self.niri.config.borrow();
        let bindings = make_binds_iter(
            &config,
            &self.niri.screenshot_ui,
            &mut self.niri.window_mru_ui,
            &self.niri.xx_hotkey_state,
            #[cfg(feature = "dbus")]
            &self.niri.global_shortcuts_portal_binds,
            self.niri.keyboard_focus.is_overview(),
            modifiers,
        );

        find_configured_bind(bindings, mod_key, trigger, mods)
    }

    fn on_pointer_button<I: InputBackend>(&mut self, event: I::PointerButtonEvent) {
        let pointer = self.niri.seat.get_pointer().unwrap();

        let serial = SERIAL_COUNTER.next_serial();

        let button = event.button();

        let button_code = event.button_code();

        let button_state = event.state();

        let mod_key = self.backend.mod_key(&self.niri.config.borrow());

        let mods = self.niri.seat.get_keyboard().unwrap().modifier_state();
        let modifiers = modifiers_from_state(mods);
        let mod_down = modifiers.contains(mod_key.to_modifiers());
        let is_overview_open = self.niri.layout.is_overview_open();
        let overview_mouse_drag_behavior = self.niri.config.borrow().overview.mouse_drag_behavior;

        if ButtonState::Released == button_state {
            if let Some(bind) = self.niri.pending_mouse_release_binds.remove(&button_code) {
                self.niri.suppressed_buttons.remove(&button_code);
                self.handle_bind(bind, false, event.time());
                return;
            }
        }

        if self.niri.suppressed_buttons.remove(&button_code) {
            return;
        }

        if ButtonState::Pressed == button_state {
            self.niri.cancel_interrupted_release_binds();

            let mut is_mru_open = false;
            if let Some(mru_output) = self.niri.window_mru_ui.output() {
                is_mru_open = true;
                if let Some(MouseButton::Left) = button {
                    let location = pointer.current_location();
                    let (output, _) = self.niri.output_under(location).unwrap();
                    if mru_output == output {
                        let pos_on_screen =
                            self.niri.cursor_screen_pos_within_output(output, location);
                        let id = self.niri.window_mru_ui.pointer_motion(pos_on_screen);
                        if id.is_some() {
                            self.confirm_mru();
                        } else {
                            self.niri.cancel_mru();
                        }
                    } else {
                        self.niri.cancel_mru();
                    }

                    self.niri.suppressed_buttons.insert(button_code);
                    return;
                }
            }

            let mut started_drag_bind = false;
            if is_overview_open
                && overview_mouse_drag_behavior == OverviewMouseDragBehavior::Legacy
                && !self.niri.screenshot_ui.is_open()
                && modifiers.is_empty()
            {
                started_drag_bind = match button {
                    Some(MouseButton::Left) => {
                        self.try_start_overview_move_window_interactively(button_code, serial)
                    }
                    Some(MouseButton::Right) => {
                        self.try_start_legacy_overview_spatial_movement(button_code, serial)
                    }
                    _ => false,
                };
            }

            let mut found_mouse_bind = false;
            if is_mru_open
                || self.niri.mods_with_mouse_binds.contains(&modifiers)
                || self.niri.xx_hotkey_state.has_mouse_bind(modifiers)
            {
                if let Some(bind) = match button {
                    // Screenshot UI takes precedence over binds.
                    Some(MouseButton::Left) if self.niri.screenshot_ui.is_open() => None,
                    _ => mouse_trigger(button),
                }
                .and_then(|trigger| self.find_pointer_bind(mod_key, trigger, mods))
                {
                    found_mouse_bind = true;
                    let drag_action = bind
                        .press_action()
                        .filter(|action| is_mouse_drag_action(action))
                        .cloned();
                    if let Some(action) = drag_action {
                        if !self.niri.is_locked() && !self.niri.screenshot_ui.is_open() {
                            started_drag_bind = if is_overview_open
                                && matches!(action, Action::MoveWindowInteractively)
                            {
                                self.try_start_overview_move_window_interactively(
                                    button_code,
                                    serial,
                                )
                            } else {
                                self.try_start_mouse_drag_action(&action, button_code, serial)
                            };
                        }
                        // The drag grab handles the button release, so drag binds don't get release
                        // actions.
                    } else {
                        self.niri.suppressed_buttons.insert(button_code);
                        if should_record_release_bind(
                            &bind,
                            self.niri.is_locked(),
                            self.niri.screenshot_ui.is_open(),
                            &self.niri.bind_cooldown_timers,
                        ) {
                            self.niri
                                .pending_mouse_release_binds
                                .insert(button_code, bind.clone());
                        }
                        if bind.has_press() {
                            self.handle_bind(bind, true, event.time());
                        }
                        return;
                    }
                }
            }

            if !started_drag_bind
                && is_overview_open
                && overview_mouse_drag_behavior == OverviewMouseDragBehavior::Binds
                && !self.niri.screenshot_ui.is_open()
            {
                if let Some(trigger) = mouse_trigger(button) {
                    let (should_start_overview_window_move, should_start_overview_view_move) = {
                        let config = self.niri.config.borrow();
                        (
                            overview_drag_bind_matches(
                                &config.binds.0,
                                mod_key,
                                trigger,
                                mods,
                                &Action::MoveWindowInteractively,
                            ),
                            overview_drag_bind_matches(
                                &config.binds.0,
                                mod_key,
                                trigger,
                                mods,
                                &Action::MoveViewOrSwitchWorkspaceInteractively,
                            ),
                        )
                    };
                    if should_start_overview_window_move {
                        started_drag_bind =
                            self.try_start_overview_move_window_interactively(button_code, serial);
                    } else if should_start_overview_view_move {
                        started_drag_bind = self
                            .try_start_move_view_or_switch_workspace_interactively(
                                button_code,
                                serial,
                            );
                    }
                }
            }

            // Built-in Mod+mouse gestures for configs that don't bind these buttons, matching the
            // historical hardcoded behavior.
            if !found_mouse_bind
                && !started_drag_bind
                && mod_down
                && !self.niri.is_locked()
                && !self.niri.screenshot_ui.is_open()
            {
                started_drag_bind = match button {
                    Some(MouseButton::Left) => {
                        self.try_start_move_window_interactively(button_code, serial)
                    }
                    Some(MouseButton::Right) => {
                        self.try_start_resize_window_interactively(button_code, serial)
                    }
                    Some(MouseButton::Middle) => self
                        .try_start_move_view_or_switch_workspace_interactively(button_code, serial),
                    _ => false,
                };
            }

            // If the drag action completed right away without starting a grab (e.g. a resize
            // double-click), don't send the click to the client.
            if started_drag_bind && !pointer.is_grabbed() {
                self.niri.suppressed_buttons.insert(button_code);
                return;
            }

            if !started_drag_bind {
                // We received an event for the regular pointer, so show it now.
                self.niri.pointer_visibility = PointerVisibility::Visible;
                self.niri.tablet_cursor_location = None;

                if let Some(mapped) = self.niri.window_under_cursor() {
                    let window = mapped.id();

                    if !is_overview_open {
                        self.niri.layout.activate_window(&window);
                    }

                    // FIXME: granular.
                    self.niri.queue_redraw_all();
                } else if let Some((output, ws)) = is_overview_open
                    .then(|| self.niri.workspace_under_cursor(false))
                    .flatten()
                {
                    let ws_idx = self.niri.layout.find_workspace_by_id(ws.id()).unwrap().0;

                    self.niri.layout.focus_output(&output);
                    self.niri.layout.toggle_overview_to_workspace(ws_idx);

                    // FIXME: granular.
                    self.niri.queue_redraw_all();
                } else if let Some(output) = self.niri.output_under_cursor() {
                    self.niri.layout.focus_output(&output);

                    // FIXME: granular.
                    self.niri.queue_redraw_all();
                }
            }
        };

        self.update_pointer_contents();

        if ButtonState::Pressed == button_state {
            let layer_under = self.niri.pointer_contents.layer.clone();
            self.niri.focus_layer_surface_if_on_demand(layer_under);
        }

        if button == Some(MouseButton::Left) && self.niri.screenshot_ui.is_open() {
            if button_state == ButtonState::Pressed {
                let pos = pointer.current_location();

                // If we'll be moving the existing selection, use the selection output.
                let output = if mod_down {
                    self.niri.screenshot_ui.selection_output()
                } else {
                    self.niri.output_under(pos).map(|(out, _)| out)
                };

                if let Some(output) = output.cloned() {
                    let geom = self.niri.global_space.output_geometry(&output).unwrap();
                    let point = (pos - geom.loc.to_f64())
                        .to_physical(output.current_scale().fractional_scale())
                        .to_i32_round();

                    if self
                        .niri
                        .screenshot_ui
                        .pointer_down(output, point, None, mod_down)
                    {
                        self.niri.queue_redraw_all();
                    }
                }
            } else if let Some(capture) = self.niri.screenshot_ui.pointer_up(None) {
                if capture {
                    self.confirm_screenshot(true);
                } else {
                    self.niri.queue_redraw_all();
                }
            }
        }

        pointer.button(
            self,
            &ButtonEvent {
                button: button_code,
                state: button_state,
                serial,
                time: event.time(),
            },
        );

        if ButtonState::Pressed == button_state {
            let replace_with_mirror_grab = pointer
                .with_grab(|_, grab| grab.as_any().is::<ClickGrab<State>>())
                .unwrap_or(false)
                .then(|| {
                    let (window, surface) = (
                        self.niri.pointer_contents.window?,
                        self.niri.pointer_contents.surface.clone()?,
                    );
                    let (window_id, _) = window;
                    let mirror_scale = self
                        .niri
                        .layout
                        .windows()
                        .find(|(_, mapped)| mapped.id() == window_id)
                        .and_then(|(_, mapped)| {
                            mapped.is_mirror().then(|| {
                                (
                                    mapped.mirror_content_transform().1,
                                    mapped.mirror_view_transform().invert(),
                                )
                            })
                        })?;
                    let location = pointer.current_location();
                    let start_surface_local = location - surface.1;
                    let start_data = PointerGrabStartData {
                        focus: Some(surface),
                        button: button_code,
                        location,
                    };
                    Some(MirrorClickGrab::new(
                        start_data,
                        start_surface_local,
                        mirror_scale.0,
                        mirror_scale.1,
                    ))
                })
                .flatten();

            if let Some(grab) = replace_with_mirror_grab {
                pointer.set_grab(self, grab, serial, Focus::Keep);
            }
        }
        pointer.frame(self);
    }

    fn on_pointer_axis<I: InputBackend>(&mut self, event: I::PointerAxisEvent) {
        self.niri.cancel_interrupted_release_binds();

        let pointer = &self.niri.seat.get_pointer().unwrap();

        let source = event.source();

        let mod_key = self.backend.mod_key(&self.niri.config.borrow());

        // We received an event for the regular pointer, so show it now. This is also needed for
        // update_pointer_contents() below to return the real contents, necessary for the pointer
        // axis event to reach the window.
        self.niri.pointer_visibility = PointerVisibility::Visible;
        self.niri.tablet_cursor_location = None;

        let timestamp = Duration::from_micros(event.time().micros());

        let horizontal_amount_v120 = event.amount_v120(Axis::Horizontal);
        let vertical_amount_v120 = event.amount_v120(Axis::Vertical);

        let mut horizontal_amount = event.amount(Axis::Horizontal).unwrap_or_else(|| {
            // Winit backend, discrete scrolling.
            horizontal_amount_v120.unwrap_or(0.0) / 120. * 15.
        });
        let mut vertical_amount = event.amount(Axis::Vertical).unwrap_or_else(|| {
            // Winit backend, discrete scrolling.
            vertical_amount_v120.unwrap_or(0.0) / 120. * 15.
        });

        // Check the contents before updating them as pointer binds are supposed to act on the
        // previous focus.
        //
        // Recompute rather than using self.niri.pointer_contents in order to take into account
        // making the pointer visible and unsetting the tablet cursor location.
        let should_handle_in_overview = self
            .niri
            .contents_under(pointer.current_location())
            .overview;

        let is_mru_open = self.niri.window_mru_ui.is_open();

        // Handle wheel scroll bindings.
        if source == AxisSource::Wheel {
            // If we have a scroll bind with current modifiers, then accumulate and don't pass to
            // Wayland. If there's no bind, reset the accumulator.
            let mods = self.niri.seat.get_keyboard().unwrap().modifier_state();
            let modifiers = modifiers_from_state(mods);
            let use_builtin_bindings = should_handle_in_overview || is_mru_open;

            if use_builtin_bindings
                || self
                    .niri
                    .mods_with_horizontal_wheel_binds
                    .contains(&modifiers)
            {
                let horizontal = horizontal_amount_v120.unwrap_or(0.);
                let ticks = self.niri.horizontal_wheel_tracker.accumulate(horizontal);
                if ticks != 0 {
                    let (bind_left, bind_right) =
                        if should_handle_in_overview && modifiers.is_empty() {
                            let bind_left = Some(Bind {
                                key: Key {
                                    trigger: Trigger::WheelScrollLeft,
                                    modifiers: Modifiers::empty(),
                                },
                                action: BoundAction::Press(Action::FocusColumnLeftUnderMouse),
                                repeat: true,
                                pass_through: None,
                                cooldown: None,
                                allow_when_locked: false,
                                allow_inhibiting: false,
                                hotkey_overlay_title: None,
                            });
                            let bind_right = Some(Bind {
                                key: Key {
                                    trigger: Trigger::WheelScrollRight,
                                    modifiers: Modifiers::empty(),
                                },
                                action: BoundAction::Press(Action::FocusColumnRightUnderMouse),
                                repeat: true,
                                pass_through: None,
                                cooldown: None,
                                allow_when_locked: false,
                                allow_inhibiting: false,
                                hotkey_overlay_title: None,
                            });
                            (bind_left, bind_right)
                        } else {
                            (
                                self.find_pointer_bind(mod_key, Trigger::WheelScrollLeft, mods),
                                self.find_pointer_bind(mod_key, Trigger::WheelScrollRight, mods),
                            )
                        };

                    if let Some(right) = bind_right {
                        for _ in 0..ticks {
                            self.handle_bind(right.clone(), true, event.time());
                        }
                    }
                    if let Some(left) = bind_left {
                        for _ in ticks..0 {
                            self.handle_bind(left.clone(), true, event.time());
                        }
                    }
                }

                horizontal_amount = 0.0;
            } else {
                self.niri.horizontal_wheel_tracker.reset();
            }

            if use_builtin_bindings
                || self
                    .niri
                    .mods_with_vertical_wheel_binds
                    .contains(&modifiers)
            {
                let vertical = vertical_amount_v120.unwrap_or(0.);
                let ticks = self.niri.vertical_wheel_tracker.accumulate(vertical);
                if ticks != 0 {
                    let (bind_up, bind_down) = if should_handle_in_overview && modifiers.is_empty()
                    {
                        let bind_up = Some(Bind {
                            key: Key {
                                trigger: Trigger::WheelScrollUp,
                                modifiers: Modifiers::empty(),
                            },
                            action: BoundAction::Press(Action::FocusWorkspaceUpUnderMouse),
                            repeat: true,
                            pass_through: None,
                            cooldown: Some(Duration::from_millis(50)),
                            allow_when_locked: false,
                            allow_inhibiting: false,
                            hotkey_overlay_title: None,
                        });
                        let bind_down = Some(Bind {
                            key: Key {
                                trigger: Trigger::WheelScrollDown,
                                modifiers: Modifiers::empty(),
                            },
                            action: BoundAction::Press(Action::FocusWorkspaceDownUnderMouse),
                            repeat: true,
                            pass_through: None,
                            cooldown: Some(Duration::from_millis(50)),
                            allow_when_locked: false,
                            allow_inhibiting: false,
                            hotkey_overlay_title: None,
                        });
                        (bind_up, bind_down)
                    } else if should_handle_in_overview && modifiers == Modifiers::SHIFT {
                        let bind_up = Some(Bind {
                            key: Key {
                                trigger: Trigger::WheelScrollUp,
                                modifiers: Modifiers::empty(),
                            },
                            action: BoundAction::Press(Action::FocusColumnLeftUnderMouse),
                            repeat: true,
                            pass_through: None,
                            cooldown: Some(Duration::from_millis(50)),
                            allow_when_locked: false,
                            allow_inhibiting: false,
                            hotkey_overlay_title: None,
                        });
                        let bind_down = Some(Bind {
                            key: Key {
                                trigger: Trigger::WheelScrollDown,
                                modifiers: Modifiers::empty(),
                            },
                            action: BoundAction::Press(Action::FocusColumnRightUnderMouse),
                            repeat: true,
                            pass_through: None,
                            cooldown: Some(Duration::from_millis(50)),
                            allow_when_locked: false,
                            allow_inhibiting: false,
                            hotkey_overlay_title: None,
                        });
                        (bind_up, bind_down)
                    } else {
                        (
                            self.find_pointer_bind(mod_key, Trigger::WheelScrollUp, mods),
                            self.find_pointer_bind(mod_key, Trigger::WheelScrollDown, mods),
                        )
                    };

                    if let Some(down) = bind_down {
                        for _ in 0..ticks {
                            self.handle_bind(down.clone(), true, event.time());
                        }
                    }
                    if let Some(up) = bind_up {
                        for _ in ticks..0 {
                            self.handle_bind(up.clone(), true, event.time());
                        }
                    }
                }

                vertical_amount = 0.0;
            } else {
                self.niri.vertical_wheel_tracker.reset();
            }

            if horizontal_amount == 0.0 && vertical_amount == 0.0 {
                return;
            }
        }
        // Handle touchpad and continuous scroll bindings.
        else if source == AxisSource::Finger || source == AxisSource::Continuous {
            let mods = self.niri.seat.get_keyboard().unwrap().modifier_state();
            let modifiers = modifiers_from_state(mods);

            let horizontal = event.amount(Axis::Horizontal).unwrap_or(0.);
            let vertical = event.amount(Axis::Vertical).unwrap_or(0.);

            if should_handle_in_overview && modifiers.is_empty() {
                let mut redraw = false;

                let action = self
                    .niri
                    .overview_scroll_swipe_gesture
                    .update(horizontal, vertical);
                let is_vertical = self.niri.overview_scroll_swipe_gesture.is_vertical();

                if action.end() {
                    if is_vertical {
                        redraw |= self
                            .niri
                            .layout
                            .workspace_switch_gesture_end(Some(true))
                            .is_some();
                    } else {
                        redraw |= self
                            .niri
                            .layout
                            .view_offset_gesture_end(Some(true))
                            .is_some();
                    }
                } else {
                    // Maybe begin, then update.
                    if is_vertical {
                        if action.begin() {
                            if let Some(output) = self.niri.output_under_cursor() {
                                self.niri
                                    .layout
                                    .workspace_switch_gesture_begin(&output, true);
                                redraw = true;
                            }
                        }

                        let res = self
                            .niri
                            .layout
                            .workspace_switch_gesture_update(vertical, timestamp, true);
                        if let Some(Some(_)) = res {
                            redraw = true;
                        }
                    } else {
                        if action.begin() {
                            if let Some((output, ws)) = self.niri.workspace_under_cursor(true) {
                                let ws_id = ws.id();
                                let ws_idx =
                                    self.niri.layout.find_workspace_by_id(ws_id).unwrap().0;

                                self.niri.layout.view_offset_gesture_begin(
                                    &output,
                                    Some(ws_idx),
                                    true,
                                );
                                redraw = true;
                            }
                        }

                        let res = self
                            .niri
                            .layout
                            .view_offset_gesture_update(horizontal, timestamp, true);
                        if let Some(Some(_)) = res {
                            redraw = true;
                        }
                    }
                }

                if redraw {
                    self.niri.queue_redraw_all();
                }

                return;
            } else {
                let mut redraw = false;
                if self.niri.overview_scroll_swipe_gesture.reset() {
                    if self.niri.overview_scroll_swipe_gesture.is_vertical() {
                        redraw |= self
                            .niri
                            .layout
                            .workspace_switch_gesture_end(Some(true))
                            .is_some();
                    } else {
                        redraw |= self
                            .niri
                            .layout
                            .view_offset_gesture_end(Some(true))
                            .is_some();
                    }
                }
                if redraw {
                    self.niri.queue_redraw_all();
                }
            }

            if is_mru_open || self.niri.mods_with_finger_scroll_binds.contains(&modifiers) {
                let ticks = self
                    .niri
                    .horizontal_finger_scroll_tracker
                    .accumulate(horizontal);
                if ticks != 0 {
                    let (bind_left, bind_right) = (
                        self.find_pointer_bind(mod_key, Trigger::TouchpadScrollLeft, mods),
                        self.find_pointer_bind(mod_key, Trigger::TouchpadScrollRight, mods),
                    );

                    if let Some(right) = bind_right {
                        for _ in 0..ticks {
                            self.handle_bind(right.clone(), true, event.time());
                        }
                    }
                    if let Some(left) = bind_left {
                        for _ in ticks..0 {
                            self.handle_bind(left.clone(), true, event.time());
                        }
                    }
                }

                let ticks = self
                    .niri
                    .vertical_finger_scroll_tracker
                    .accumulate(vertical);
                if ticks != 0 {
                    let (bind_up, bind_down) = (
                        self.find_pointer_bind(mod_key, Trigger::TouchpadScrollUp, mods),
                        self.find_pointer_bind(mod_key, Trigger::TouchpadScrollDown, mods),
                    );

                    if let Some(down) = bind_down {
                        for _ in 0..ticks {
                            self.handle_bind(down.clone(), true, event.time());
                        }
                    }
                    if let Some(up) = bind_up {
                        for _ in ticks..0 {
                            self.handle_bind(up.clone(), true, event.time());
                        }
                    }
                }

                return;
            } else {
                self.niri.horizontal_finger_scroll_tracker.reset();
                self.niri.vertical_finger_scroll_tracker.reset();
            }
        }

        self.update_pointer_contents();

        let device_scroll_factor = {
            let config = self.niri.config.borrow();
            match source {
                AxisSource::Wheel => config.input.mouse.scroll_factor,
                AxisSource::Finger => config.input.touchpad.scroll_factor,
                _ => None,
            }
        };

        // Get window-specific scroll factor
        let window_scroll_factor = pointer
            .current_focus()
            .map(|focused| self.niri.find_root_shell_surface(&focused))
            .and_then(|root| self.niri.layout.find_window_and_output(&root).unzip().0)
            .and_then(|window| window.rules().scroll_factor)
            .unwrap_or(1.);

        // Determine final scroll factors based on configuration
        let (horizontal_factor, vertical_factor) = device_scroll_factor
            .map(|x| x.h_v_factors())
            .unwrap_or((1.0, 1.0));
        let (horizontal_factor, vertical_factor) = (
            horizontal_factor * window_scroll_factor,
            vertical_factor * window_scroll_factor,
        );

        let horizontal_amount = horizontal_amount * horizontal_factor;
        let vertical_amount = vertical_amount * vertical_factor;

        let horizontal_amount_v120 = horizontal_amount_v120.map(|x| x * horizontal_factor);
        let vertical_amount_v120 = vertical_amount_v120.map(|x| x * vertical_factor);

        let mut frame = AxisFrame::new(event.time()).source(source);
        if horizontal_amount != 0.0 {
            frame = frame
                .relative_direction(Axis::Horizontal, event.relative_direction(Axis::Horizontal));
            frame = frame.value(Axis::Horizontal, horizontal_amount);
            if let Some(v120) = horizontal_amount_v120 {
                frame = frame.v120(Axis::Horizontal, v120 as i32);
            }
        }
        if vertical_amount != 0.0 {
            frame =
                frame.relative_direction(Axis::Vertical, event.relative_direction(Axis::Vertical));
            frame = frame.value(Axis::Vertical, vertical_amount);
            if let Some(v120) = vertical_amount_v120 {
                frame = frame.v120(Axis::Vertical, v120 as i32);
            }
        }

        if source == AxisSource::Finger || source == AxisSource::Continuous {
            if event.amount(Axis::Horizontal) == Some(0.0) {
                frame = frame.stop(Axis::Horizontal);
            }
            if event.amount(Axis::Vertical) == Some(0.0) {
                frame = frame.stop(Axis::Vertical);
            }
        }

        pointer.axis(self, frame);
        pointer.frame(self);
    }

    fn on_tablet_tool_axis<I: InputBackend>(&mut self, event: I::TabletToolAxisEvent)
    where
        I::Device: 'static, // Needed for downcasting.
    {
        self.update_tablet_tool::<I>(&event, true);
    }

    fn update_tablet_tool<I: InputBackend>(
        &mut self,
        event: &(impl Event<I> + TabletToolEvent<I>),
        send_frame: bool,
    ) where
        I::Device: 'static,
    {
        let Some(pos) = self.compute_tablet_position(event) else {
            return;
        };
        let pos = self.map_absolute_position_to_zoom(pos);

        // Move the zoom focal point before hit-testing so that the contents under the cursor
        // match where the cursor is displayed.
        if let Some((output, _)) = self.niri.output_under(pos) {
            let output = output.clone();
            self.niri.update_zoom_base_focal(&output, pos, None);
        }

        let tool_desc = event.tool();

        if self
            .niri
            .active_tablet_grab
            .as_ref()
            .is_some_and(|press| press.tool == tool_desc)
        {
            self.drive_pointer_grab_from_tablet_motion(pos, event.time());
            self.niri.pointer_visibility = PointerVisibility::Visible;
            self.niri.tablet_cursor_location = Some(pos);
        } else {
            if let Some(output) = self.niri.screenshot_ui.selection_output() {
                let geom = self.niri.global_space.output_geometry(output).unwrap();
                let point = (pos - geom.loc.to_f64())
                    .to_physical(output.current_scale().fractional_scale())
                    .to_i32_round::<i32>();

                self.niri.screenshot_ui.pointer_motion(point, None);
            }

            if let Some(mru_output) = self.niri.window_mru_ui.output() {
                if let Some((output, _)) = self.niri.output_under(pos) {
                    if mru_output == output {
                        let pos_on_screen = self.niri.cursor_screen_pos_within_output(output, pos);
                        self.niri.window_mru_ui.pointer_motion(pos_on_screen);
                    }
                }
            }

            let under = self.niri.contents_under(pos);

            let tablet_seat = self.niri.seat.tablet_seat();
            let tool = tablet_seat.get_tool(&tool_desc);
            if let Some(tool) = tool {
                // Don't move focus around while a native tablet tool grab (e.g. interactive move)
                // is active.
                if !tool.is_grabbed() && self.niri.popup_grab.is_none() {
                    let prev_location = self.niri.tablet_cursor_location.unwrap_or_else(|| {
                        // Do focus-follows-mouse when entering the tablet.
                        let pointer = self.niri.seat.get_pointer().unwrap();
                        pointer.current_location()
                    });
                    self.niri.handle_focus_follows_mouse(prev_location, &under);
                }

                let time = event.time();

                let frame = tablet::tool::AxisFrame {
                    pressure: event.pressure_has_changed().then(|| event.pressure()),
                    distance: event.distance_has_changed().then(|| event.distance()),
                    tilt: event.tilt_has_changed().then(|| event.tilt()),
                    rotation: event.rotation_has_changed().then(|| event.rotation()),
                    slider: event.slider_has_changed().then(|| event.slider_position()),
                    wheel: event
                        .wheel_has_changed()
                        .then(|| (event.wheel_delta(), event.wheel_delta_discrete())),
                };

                tool.motion(
                    self,
                    under.surface,
                    &tablet::tool::MotionEvent {
                        location: pos,
                        serial: SERIAL_COUNTER.next_serial(),
                        time,
                    },
                );

                // Set axis after motion to ensure it reaches the new focus surface.
                tool.axis(self, frame);

                if send_frame {
                    tool.frame(self, time);
                }

                self.niri.pointer_visibility = PointerVisibility::Visible;
                self.niri.tablet_cursor_location = Some(pos);
            }
        }

        if let Some(output) = self.niri.screenshot_ui.selection_output() {
            let point = self.screenshot_ui_point_on_output(output, pos);
            self.niri.screenshot_ui.pointer_motion(point, None);
        }

        // Redraw to update the cursor position.
        // FIXME: redraw only outputs overlapping the cursor.
        self.niri.queue_redraw_all();
    }

    fn on_tablet_tool_tip<I: InputBackend>(&mut self, event: I::TabletToolTipEvent)
    where
        I::Device: 'static,
    {
        let press = TabletToolPress {
            tool: event.tool(),
            button: BTN_TOUCH,
        };

        let tool = self.niri.seat.tablet_seat().get_tool(&press.tool);

        let Some(tool) = tool else {
            return;
        };

        let tip_state = event.tip_state();
        if tip_state == TabletToolTipState::Down {
            // Tip events can come together with axis event data with no separate axis event.
            self.update_tablet_tool::<I>(&event, false);
        }

        let serial = SERIAL_COUNTER.next_serial();
        let time = event.time();

        match tip_state {
            TabletToolTipState::Down => {
                self.niri.cancel_interrupted_release_binds();

                if self.maybe_handle_tablet_bind_press(
                    Trigger::TabletPress,
                    press,
                    self.niri.tablet_cursor_location,
                    time,
                ) {
                    tool.frame(self, time);
                    return;
                }

                if let Some(pos) = self.niri.tablet_cursor_location {
                    let under = self.niri.contents_under(pos);

                    let mod_key = self.backend.mod_key(&self.niri.config.borrow());
                    let mods = self.niri.seat.get_keyboard().unwrap().modifier_state();
                    let modifiers = modifiers_from_state(mods);
                    let mod_down = modifiers.contains(mod_key.to_modifiers());

                    if self.niri.screenshot_ui.is_open() {
                        // If we'll be moving the existing selection, use the selection output.
                        let output = if mod_down {
                            self.niri.screenshot_ui.selection_output()
                        } else {
                            under.output.as_ref()
                        };

                        if let Some(output) = output.cloned() {
                            let geom = self.niri.global_space.output_geometry(&output).unwrap();
                            let point = (pos - geom.loc.to_f64())
                                .to_physical(output.current_scale().fractional_scale())
                                .to_i32_round();

                            if self
                                .niri
                                .screenshot_ui
                                .pointer_down(output, point, None, mod_down)
                            {
                                self.niri.queue_redraw_all();
                            }
                        }
                    } else if let Some(mru_output) = self.niri.window_mru_ui.output() {
                        if let Some((output, _)) = self.niri.output_under(pos) {
                            if mru_output == output {
                                let pos_on_screen =
                                    self.niri.cursor_screen_pos_within_output(output, pos);
                                let id = self.niri.window_mru_ui.pointer_motion(pos_on_screen);
                                if id.is_some() {
                                    self.confirm_mru();
                                } else {
                                    self.niri.cancel_mru();
                                }
                            } else {
                                self.niri.cancel_mru();
                            }
                        }
                    } else if !tool.is_grabbed() {
                        if under.overview && !mod_down && under.output.is_some() {
                            let (output, pos_within_output) = self.niri.output_under(pos).unwrap();
                            let output = output.clone();

                            let mut matched_narrow = true;
                            let mut ws = self.niri.workspace_under(false, pos);
                            if ws.is_none() {
                                matched_narrow = false;
                                ws = self.niri.workspace_under(true, pos);
                            }
                            let ws_id = ws.map(|(_, ws)| ws.id());

                            let mapped = self.niri.window_under(pos);
                            let window = mapped.map(|mapped| mapped.id());

                            let start_data = TabletToolGrabStartData {
                                focus: None,
                                trigger: tablet::tool::GrabTrigger::Tip,
                                location: pos,
                            };
                            let start_data = AnyStartData::TabletTool(start_data);
                            let start_timestamp = Duration::from_micros(event.time().micros());
                            let grab = TouchOverviewGrab::new(
                                start_data,
                                start_timestamp,
                                output,
                                pos_within_output,
                                ws_id,
                                matched_narrow,
                                window,
                            );
                            tool.set_grab(self, grab, time, serial, Focus::Clear);
                        } else if let Some((window, _)) = under.window {
                            self.niri.layout.activate_window(&window);

                            // Check if we need to start a tablet tool move grab.
                            if mod_down {
                                let start_data = TabletToolGrabStartData {
                                    focus: None,
                                    trigger: tablet::tool::GrabTrigger::Tip,
                                    location: pos,
                                };
                                let start_data = AnyStartData::TabletTool(start_data);
                                let icon = CursorIcon::Grabbing;
                                if let Some(grab) =
                                    MoveGrab::new(self, start_data, window, true, Some(icon))
                                {
                                    tool.set_grab(self, grab, time, serial, Focus::Clear);
                                }
                            }

                            // FIXME: granular.
                            self.niri.queue_redraw_all();
                        } else if let Some(output) = under.output {
                            self.niri.layout.focus_output(&output);

                            // FIXME: granular.
                            self.niri.queue_redraw_all();
                        }
                        self.niri.focus_layer_surface_if_on_demand(under.layer);
                    }
                }

                tool.down(self, &tablet::tool::DownEvent { serial, time });
            }
            TabletToolTipState::Up => {
                if self.finish_suppressed_tablet_press(&press, time) {
                    return;
                }

                if let Some(capture) = self.niri.screenshot_ui.pointer_up(None) {
                    if capture {
                        self.confirm_screenshot(true);
                    } else {
                        self.niri.queue_redraw_all();
                    }
                }

                tool.up(self, &tablet::tool::UpEvent { serial, time });

                self.update_tablet_tool::<I>(&event, false);
            }
        }

        tool.frame(self, time);
    }

    fn on_tablet_tool_proximity<I: InputBackend>(&mut self, event: I::TabletToolProximityEvent)
    where
        I::Device: 'static, // Needed for downcasting.
    {
        let Some(pos) = self.compute_tablet_position(&event) else {
            return;
        };

        let under = self.niri.contents_under(pos);

        let tablet_seat = self.niri.seat.tablet_seat();
        let display_handle = self.niri.display_handle.clone();
        let tool_desc = event.tool();
        let tool = tablet_seat
            .get_tool(&tool_desc)
            .unwrap_or_else(|| tablet_seat.add_wp_tool(self, &display_handle, &tool_desc));
        let tablet = tablet_seat.get_tablet(&TabletDescriptor::from(&event.device()));
        if let Some(tablet) = tablet {
            let serial = SERIAL_COUNTER.next_serial();
            let time = event.time();

            match event.state() {
                ProximityState::In => {
                    if !tool.is_grabbed() && self.niri.popup_grab.is_none() {
                        let prev_location = self.niri.tablet_cursor_location.unwrap_or_else(|| {
                            // Do focus-follows-mouse when entering the tablet.
                            let pointer = self.niri.seat.get_pointer().unwrap();
                            pointer.current_location()
                        });
                        self.niri.handle_focus_follows_mouse(prev_location, &under);
                    }

                    let frame = tablet::tool::AxisFrame {
                        pressure: event.pressure_has_changed().then(|| event.pressure()),
                        distance: event.distance_has_changed().then(|| event.distance()),
                        tilt: event.tilt_has_changed().then(|| event.tilt()),
                        rotation: event.rotation_has_changed().then(|| event.rotation()),
                        slider: event.slider_has_changed().then(|| event.slider_position()),
                        wheel: event
                            .wheel_has_changed()
                            .then(|| (event.wheel_delta(), event.wheel_delta_discrete())),
                    };

                    tool.proximity_in(
                        self,
                        under.surface,
                        tablet,
                        &tablet::tool::ProximityInEvent {
                            location: pos,
                            axis: Some(frame),
                            serial,
                            time,
                        },
                    );

                    // Is proximity in usually immediately followed by other events like button? If
                    // so, then it might be worth delaying this frame() until the loop callback to
                    // batch all of them in.
                    tool.frame(self, time);

                    self.niri.pointer_visibility = PointerVisibility::Visible;
                    self.niri.tablet_cursor_location = Some(pos);
                }
                ProximityState::Out => {
                    self.clear_suppressed_tablet_presses_for_tool(&tool_desc, time);
                    tool.proximity_out(self, &tablet::tool::ProximityOutEvent { serial, time });
                    tool.frame(self, time);

                    // Move the mouse pointer here to avoid discontinuity.
                    //
                    // Plus, Wayland SDL2 currently warps the pointer into some weird
                    // location on proximity out, so this should help it a little.
                    if let Some(pos) = self.niri.tablet_cursor_location {
                        self.move_cursor(pos);
                    }

                    self.niri.pointer_visibility = PointerVisibility::Visible;
                    self.niri.tablet_cursor_location = None;
                }
            }

            // FIXME: granular.
            self.niri.queue_redraw_all();
        }
    }

    fn on_tablet_tool_button<I: InputBackend>(&mut self, event: I::TabletToolButtonEvent) {
        let press = TabletToolPress {
            tool: event.tool(),
            button: event.button(),
        };
        let button_state = event.button_state();
        let time = event.time();

        if button_state == ButtonState::Released
            && self.finish_suppressed_tablet_press(&press, time)
        {
            return;
        }

        if button_state == ButtonState::Pressed {
            self.niri.cancel_interrupted_release_binds();
        }

        if button_state == ButtonState::Pressed
            && self.maybe_handle_tablet_bind_press(
                Trigger::TabletButton(press.button),
                press.clone(),
                self.niri.tablet_cursor_location,
                time,
            )
        {
            return;
        }

        let tool = self.niri.seat.tablet_seat().get_tool(&press.tool);
        if let Some(tool) = tool {
            tool.button(
                self,
                &tablet::tool::ButtonEvent {
                    serial: SERIAL_COUNTER.next_serial(),
                    button: press.button,
                    state: button_state,
                    time,
                },
            );

            tool.frame(self, time);
        }
    }

    fn on_gesture_swipe_begin<I: InputBackend>(&mut self, event: I::GestureSwipeBeginEvent) {
        self.niri.cancel_interrupted_release_binds();

        if self.niri.window_mru_ui.is_open() || self.niri.screenshot_ui.is_open() {
            // Don't start swipe gestures while in the compositor UI.
            return;
        }

        if !self.niri.is_locked() {
            if event.fingers() == 3 {
                self.niri.gesture_swipe_3f_cumulative = Some((0., 0.));

                // We handled this event.
                return;
            } else if event.fingers() == 4 {
                self.niri.layout.overview_gesture_begin();
                self.niri.queue_redraw_all();

                // We handled this event.
                return;
            }
        }

        let serial = SERIAL_COUNTER.next_serial();
        let pointer = self.niri.seat.get_pointer().unwrap();

        if self.update_pointer_contents() {
            pointer.frame(self);
        }

        pointer.gesture_swipe_begin(
            self,
            &GestureSwipeBeginEvent {
                serial,
                time: event.time(),
                fingers: event.fingers(),
            },
        );
    }

    fn on_gesture_swipe_update<I: InputBackend + 'static>(
        &mut self,
        event: I::GestureSwipeUpdateEvent,
    ) where
        I::Device: 'static,
    {
        let mut delta_x = event.delta_x();
        let mut delta_y = event.delta_y();

        if let Some(libinput_event) =
            (&event as &dyn Any).downcast_ref::<input::event::gesture::GestureSwipeUpdateEvent>()
        {
            delta_x = libinput_event.dx_unaccelerated();
            delta_y = libinput_event.dy_unaccelerated();
        }

        let uninverted_delta_y = delta_y;

        let device = event.device();
        if let Some(device) = (&device as &dyn Any).downcast_ref::<input::Device>() {
            if device.config_scroll_natural_scroll_enabled() {
                delta_x = -delta_x;
                delta_y = -delta_y;
            }
        }

        let is_overview_open = self.niri.layout.is_overview_open();

        if let Some((cx, cy)) = &mut self.niri.gesture_swipe_3f_cumulative {
            *cx += delta_x;
            *cy += delta_y;

            // Check if the gesture moved far enough to decide. Threshold copied from GNOME Shell.
            let (cx, cy) = (*cx, *cy);
            if cx * cx + cy * cy >= 16. * 16. {
                self.niri.gesture_swipe_3f_cumulative = None;

                if let Some(output) = self.niri.output_under_cursor() {
                    if cx.abs() > cy.abs() {
                        let output_ws = if is_overview_open {
                            self.niri.workspace_under_cursor(true)
                        } else {
                            // We don't want to accidentally "catch" the wrong workspace during
                            // animations.
                            self.niri.output_under_cursor().and_then(|output| {
                                let mon = self.niri.layout.monitor_for_output(&output)?;
                                Some((output, mon.active_workspace_ref()))
                            })
                        };

                        if let Some((output, ws)) = output_ws {
                            let ws_idx = self.niri.layout.find_workspace_by_id(ws.id()).unwrap().0;
                            self.niri
                                .layout
                                .view_offset_gesture_begin(&output, Some(ws_idx), true);
                        }
                    } else {
                        self.niri
                            .layout
                            .workspace_switch_gesture_begin(&output, true);
                    }
                }
            }
        }

        let timestamp = Duration::from_micros(event.time().micros());

        let mut handled = false;
        let res = self
            .niri
            .layout
            .workspace_switch_gesture_update(delta_y, timestamp, true);
        if let Some(output) = res {
            if let Some(output) = output {
                self.niri.queue_redraw(&output);
            }
            handled = true;
        }

        let res = self
            .niri
            .layout
            .view_offset_gesture_update(delta_x, timestamp, true);
        if let Some(output) = res {
            if let Some(output) = output {
                self.niri.queue_redraw(&output);
            }
            handled = true;
        }

        let res = self
            .niri
            .layout
            .overview_gesture_update(-uninverted_delta_y, timestamp);
        if let Some(redraw) = res {
            if redraw {
                self.niri.queue_redraw_all();
            }
            handled = true;
        }

        if handled {
            // We handled this event.
            return;
        }

        let pointer = self.niri.seat.get_pointer().unwrap();

        if self.update_pointer_contents() {
            pointer.frame(self);
        }

        pointer.gesture_swipe_update(
            self,
            &GestureSwipeUpdateEvent {
                time: event.time(),
                delta: event.delta(),
            },
        );
    }

    fn on_gesture_swipe_end<I: InputBackend>(&mut self, event: I::GestureSwipeEndEvent) {
        self.niri.gesture_swipe_3f_cumulative = None;

        let mut handled = false;
        let res = self.niri.layout.workspace_switch_gesture_end(Some(true));
        if let Some(output) = res {
            self.niri.queue_redraw(&output);
            handled = true;
        }

        let res = self.niri.layout.view_offset_gesture_end(Some(true));
        if let Some(output) = res {
            self.niri.queue_redraw(&output);
            handled = true;
        }

        let res = self.niri.layout.overview_gesture_end();
        if res {
            self.niri.queue_redraw_all();
            handled = true;
        }

        if handled {
            // We handled this event.
            return;
        }

        let serial = SERIAL_COUNTER.next_serial();
        let pointer = self.niri.seat.get_pointer().unwrap();

        if self.update_pointer_contents() {
            pointer.frame(self);
        }

        pointer.gesture_swipe_end(
            self,
            &GestureSwipeEndEvent {
                serial,
                time: event.time(),
                cancelled: event.cancelled(),
            },
        );
    }

    fn on_gesture_pinch_begin<I: InputBackend>(&mut self, event: I::GesturePinchBeginEvent) {
        self.niri.cancel_interrupted_release_binds();

        let serial = SERIAL_COUNTER.next_serial();
        let pointer = self.niri.seat.get_pointer().unwrap();

        if self.update_pointer_contents() {
            pointer.frame(self);
        }

        // Finish any zoom pinch whose end we somehow missed so that it doesn't get stuck.
        self.zoom_pinch_end(true);

        if event.fingers() == 3 && self.zoom_pinch_begin() {
            return;
        }
        pointer.gesture_pinch_begin(
            self,
            &GesturePinchBeginEvent {
                serial,
                time: event.time(),
                fingers: event.fingers(),
            },
        );
    }

    fn on_gesture_pinch_update<I: InputBackend>(&mut self, event: I::GesturePinchUpdateEvent) {
        let pointer = self.niri.seat.get_pointer().unwrap();

        if self.update_pointer_contents() {
            pointer.frame(self);
        }

        let timestamp = Duration::from_micros(event.time().micros());
        if self.zoom_pinch_update(event.scale(), timestamp) {
            return;
        }
        let input_sensitivity = self
            .niri
            .config
            .borrow()
            .input
            .touchpad
            .pinch_sensitivity
            .map(|x| x.0)
            .unwrap_or(1.);
        let window_sensitivity = pointer
            .current_focus()
            .map(|focused| self.niri.find_root_shell_surface(&focused))
            .and_then(|root| self.niri.layout.find_window_and_output(&root).unzip().0)
            .and_then(|window| window.rules().pinch_sensitivity)
            .unwrap_or(1.);
        let sensitivity = input_sensitivity * window_sensitivity;

        pointer.gesture_pinch_update(
            self,
            &GesturePinchUpdateEvent {
                time: event.time(),
                delta: event.delta(),
                scale: event.scale().powf(sensitivity),
                rotation: event.rotation(),
            },
        );
    }

    fn on_gesture_pinch_end<I: InputBackend>(&mut self, event: I::GesturePinchEndEvent) {
        let serial = SERIAL_COUNTER.next_serial();
        let pointer = self.niri.seat.get_pointer().unwrap();

        if self.update_pointer_contents() {
            pointer.frame(self);
        }

        if self.zoom_pinch_end(event.cancelled()) {
            return;
        }

        pointer.gesture_pinch_end(
            self,
            &GesturePinchEndEvent {
                serial,
                time: event.time(),
                cancelled: event.cancelled(),
            },
        );
    }

    /// Starts a zoom pinch gesture on the output under the cursor.
    ///
    /// Returns `false` if the pinch should go to the client instead.
    pub(crate) fn zoom_pinch_begin(&mut self) -> bool {
        let Some(output) = self.niri.output_under_cursor() else {
            return false;
        };
        // Always intercept the pinch for zoom control when zoom state exists. This allows
        // pinch-to-zoom from unzoomed state (level == 1.0).
        if !self.niri.layout.has_zoom_for_output(&output) {
            return false;
        }

        let cursor_global = self.niri.seat.get_pointer().unwrap().current_location();
        let output_geo = self
            .niri
            .global_space
            .output_geometry(&output)
            .map(|g| g.to_f64());
        let cursor_local = output_geo.map(|g| cursor_global - g.loc);
        let output_size = output_geo.map(|g| g.size);
        let movement_mode = Some(self.niri.config.borrow().zoom.movement_mode);
        self.niri
            .layout
            .zoom_gesture_begin(&output, cursor_local, output_size, movement_mode);
        self.niri.zoom_pinch_output = Some(output.downgrade());
        true
    }

    /// Updates the ongoing zoom pinch gesture.
    ///
    /// Returns `false` if there's no zoom pinch gesture and the event should go to the client.
    pub(crate) fn zoom_pinch_update(&mut self, scale: f64, timestamp: Duration) -> bool {
        let Some(output) = &self.niri.zoom_pinch_output else {
            return false;
        };

        // The gesture belongs to the output where it began, regardless of where the cursor is
        // now. If that output was removed, its gesture is gone too; keep consuming the events.
        if let Some(output) = output.upgrade() {
            let sensitivity = self.niri.config.borrow().zoom.pinch_sensitivity
                * output.current_scale().fractional_scale();
            if self
                .niri
                .layout
                .zoom_gesture_update(&output, scale, sensitivity, timestamp)
                .is_some()
            {
                self.niri.queue_redraw(&output);
            }
        }

        true
    }

    /// Ends the ongoing zoom pinch gesture.
    ///
    /// Returns `false` if there's no zoom pinch gesture and the event should go to the client.
    pub(crate) fn zoom_pinch_end(&mut self, cancelled: bool) -> bool {
        let Some(output) = self.niri.zoom_pinch_output.take() else {
            return false;
        };

        if let Some(output) = output.upgrade() {
            if self
                .niri
                .layout
                .zoom_gesture_end(&output, cancelled)
                .is_some()
            {
                self.niri.queue_redraw(&output);
            }
        }

        true
    }

    fn on_gesture_hold_begin<I: InputBackend>(&mut self, event: I::GestureHoldBeginEvent) {
        self.niri.cancel_interrupted_release_binds();

        let serial = SERIAL_COUNTER.next_serial();
        let pointer = self.niri.seat.get_pointer().unwrap();

        if self.update_pointer_contents() {
            pointer.frame(self);
        }

        pointer.gesture_hold_begin(
            self,
            &GestureHoldBeginEvent {
                serial,
                time: event.time(),
                fingers: event.fingers(),
            },
        );
    }

    fn on_gesture_hold_end<I: InputBackend>(&mut self, event: I::GestureHoldEndEvent) {
        let serial = SERIAL_COUNTER.next_serial();
        let pointer = self.niri.seat.get_pointer().unwrap();

        if self.update_pointer_contents() {
            pointer.frame(self);
        }

        pointer.gesture_hold_end(
            self,
            &GestureHoldEndEvent {
                serial,
                time: event.time(),
                cancelled: event.cancelled(),
            },
        );
    }

    fn compute_absolute_location<I: InputBackend>(
        &self,
        evt: &impl AbsolutePositionEvent<I>,
        fallback_output: Option<&Output>,
    ) -> Option<Point<f64, Logical>> {
        let output = evt.device().output(self);
        let output = output.filter(|output| self.niri.output_exists(output));
        let output = output.as_ref().or(fallback_output)?;
        let output_geo = self.niri.global_space.output_geometry(output).unwrap();
        let transform = output.current_transform();
        let size = transform.invert().transform_size(output_geo.size);
        Some(
            transform.transform_point_in(evt.position_transformed(size), &size.to_f64())
                + output_geo.loc.to_f64(),
        )
    }

    /// Computes the cursor position for the touch event.
    ///
    /// This function handles the touch output mapping, as well as coordinate transform
    fn compute_touch_location<I: InputBackend>(
        &self,
        evt: &impl AbsolutePositionEvent<I>,
    ) -> Option<Point<f64, Logical>> {
        self.compute_absolute_location(evt, self.niri.output_for_touch())
    }

    /// Maps an absolute pointer or tablet position through the zoom when zoom is locked.
    ///
    /// With locked zoom the view doesn't follow the device, so the whole output area maps onto
    /// the zoomed viewport, i.e. the device points at what is displayed under it. With unlocked
    /// zoom the device covers the whole output and the view follows it.
    fn map_absolute_position_to_zoom(&self, pos: Point<f64, Logical>) -> Point<f64, Logical> {
        if let Some((output, _)) = self.niri.output_under(pos) {
            if self.niri.layout.zoom_locked_for_output(output) {
                return self.niri.unzoom_screen_pos(pos);
            }
        }
        pos
    }

    fn screenshot_ui_point_on_output(
        &self,
        output: &Output,
        pos: Point<f64, Logical>,
    ) -> Point<i32, Physical> {
        let geom = self.niri.global_space.output_geometry(output).unwrap();
        let mut point = (pos - geom.loc.to_f64())
            .to_physical(output.current_scale().fractional_scale())
            .to_i32_round::<i32>();

        let size = output.current_mode().unwrap().size;
        let transform = output.current_transform();
        let size = transform.transform_size(size);
        point.x = point.x.clamp(0, size.w - 1);
        point.y = point.y.clamp(0, size.h - 1);
        point
    }

    fn on_touch_down<I: InputBackend>(&mut self, evt: I::TouchDownEvent) {
        let Some(handle) = self.niri.seat.get_touch() else {
            return;
        };
        let Some(pos) = self.compute_touch_location(&evt) else {
            return;
        };
        // Touchscreens point at what is displayed under the finger.
        let pos = self.niri.unzoom_screen_pos(pos);
        let slot = evt.slot();

        self.niri.cancel_interrupted_release_binds();

        let serial = SERIAL_COUNTER.next_serial();

        // Must be before computing what's under the finger as it can unset the overview grab.
        let gestures_enabled = self.niri.touchscreen_gestures_enabled() && !self.niri.is_locked();
        if gestures_enabled {
            self.maybe_start_touch_swipe(slot, pos, serial, evt.time());
        }
        self.niri.touch_points.insert(slot, pos);

        let under = self.niri.contents_under(pos);

        let mod_key = self.backend.mod_key(&self.niri.config.borrow());
        let mods = self.niri.seat.get_keyboard().unwrap().modifier_state();
        let mods = modifiers_from_state(mods);
        let mod_down = mods.contains(mod_key.to_modifiers());

        if self.niri.screenshot_ui.is_open() {
            // If we'll be moving the existing selection, use the selection output.
            let output = if mod_down {
                self.niri.screenshot_ui.selection_output()
            } else {
                under.output.as_ref()
            };

            if let Some(output) = output.cloned() {
                let geom = self.niri.global_space.output_geometry(&output).unwrap();
                let point = (pos - geom.loc.to_f64())
                    .to_physical(output.current_scale().fractional_scale())
                    .to_i32_round();

                if self
                    .niri
                    .screenshot_ui
                    .pointer_down(output, point, Some(slot), mod_down)
                {
                    self.niri.queue_redraw_all();
                }
            }
        } else if let Some(mru_output) = self.niri.window_mru_ui.output() {
            if let Some((output, _)) = self.niri.output_under(pos) {
                if mru_output == output {
                    let pos_on_screen = self.niri.cursor_screen_pos_within_output(output, pos);
                    let id = self.niri.window_mru_ui.pointer_motion(pos_on_screen);
                    if id.is_some() {
                        self.confirm_mru();
                    } else {
                        self.niri.cancel_mru();
                    }
                } else {
                    self.niri.cancel_mru();
                }
            }
        } else if !handle.is_grabbed() {
            if under.overview && !mod_down && under.output.is_some() {
                let (output, pos_within_output) = self.niri.output_under(pos).unwrap();
                let output = output.clone();

                let mut matched_narrow = true;
                let mut ws = self.niri.workspace_under(false, pos);
                if ws.is_none() {
                    matched_narrow = false;
                    ws = self.niri.workspace_under(true, pos);
                }
                let ws_id = ws.map(|(_, ws)| ws.id());

                let mapped = self.niri.window_under(pos);
                let window = mapped.map(|mapped| mapped.id());

                let start_data = TouchGrabStartData {
                    focus: None,
                    slot,
                    location: pos,
                };
                let start_data = AnyStartData::Touch(start_data);
                let start_timestamp = Duration::from_micros(evt.time().micros());
                let grab = TouchOverviewGrab::new(
                    start_data,
                    start_timestamp,
                    output,
                    pos_within_output,
                    ws_id,
                    matched_narrow,
                    window,
                );
                handle.set_grab(self, grab, serial);

                // The grab activates the window or the workspace by itself.
                self.niri.pending_touch_focus = Some(PendingTouchFocus {
                    window: None,
                    output: None,
                    layer: under.layer,
                });
                if !gestures_enabled {
                    self.niri.apply_pending_touch_focus();
                }
            } else {
                let window = under.window.as_ref().map(|(window, _)| *window);
                self.niri.pending_touch_focus = Some(PendingTouchFocus {
                    window,
                    output: under.output,
                    layer: under.layer,
                });

                // This may be the first finger of a swipe, which shouldn't change the focus. So,
                // when swipes are possible, wait until the finger lifts.
                if !gestures_enabled || mod_down {
                    self.niri.apply_pending_touch_focus();
                }

                // Check if we need to start a touch move grab.
                if let Some(window) = window.filter(|_| mod_down) {
                    let start_data = TouchGrabStartData {
                        focus: None,
                        slot,
                        location: pos,
                    };
                    let start_data = AnyStartData::Touch(start_data);
                    if let Some(grab) = MoveGrab::new(self, start_data, window, true, None) {
                        handle.set_grab(self, grab, serial);
                    }
                }
            }
        };

        let mirror_focus = under.window.as_ref().zip(under.surface.clone());
        handle.down(
            self,
            under.surface,
            &DownEvent {
                slot,
                location: pos,
                serial,
                time: evt.time(),
            },
        );

        // Like MirrorClickGrab for the pointer: keep remapping the focus origin through the
        // mirror's scale and transform while the touch point is down.
        let is_touch_down_grab = handle
            .with_grab(|grab_serial, grab| {
                grab_serial == serial && grab.as_any().is::<TouchDownGrab<State>>()
            })
            .unwrap_or(false);
        if let Some(((window, _), surface)) = mirror_focus.filter(|_| is_touch_down_grab) {
            let mirror = self
                .niri
                .layout
                .windows()
                .find(|(_, mapped)| mapped.id() == *window && mapped.is_mirror())
                .map(|(_, mapped)| {
                    (
                        mapped.mirror_content_transform().1,
                        mapped.mirror_view_transform().invert(),
                    )
                });
            if let Some((mirror_scale, inverse_transform)) = mirror {
                let start_surface_local = pos - surface.1;
                let start_data = TouchGrabStartData {
                    focus: Some(surface),
                    slot,
                    location: pos,
                };
                let grab = MirrorTouchDownGrab::new(
                    start_data,
                    start_surface_local,
                    mirror_scale,
                    inverse_transform,
                );
                handle.set_grab(self, grab, serial);
            }
        }

        // We're using touch, hide the pointer.
        self.niri.pointer_visibility = PointerVisibility::Disabled;
    }
    /// Whether more fingers can turn the ongoing touch into a swipe.
    ///
    /// This is so for plain touches, but not when moving or resizing a window, or during DnD.
    fn touch_can_become_swipe(handle: &TouchHandle<State>) -> bool {
        handle
            .with_grab(|_, grab| {
                let grab = grab.as_any();
                grab.is::<TouchDownGrab<State>>()
                    || grab.is::<MirrorTouchDownGrab>()
                    || grab
                        .downcast_ref::<TouchOverviewGrab>()
                        .is_some_and(|grab| !grab.is_interactive_move())
            })
            .unwrap_or(true)
    }

    /// Starts a touchscreen swipe if the finger that is about to go down makes it one.
    fn maybe_start_touch_swipe(
        &mut self,
        slot: TouchSlot,
        pos: Point<f64, Logical>,
        serial: Serial,
        time: InputTime,
    ) {
        let mut points = self.niri.touch_points.clone();
        points.remove(&slot);
        if points.len() + 1 < touch_swipe_grab::MIN_FINGERS {
            return;
        }

        if self.niri.screenshot_ui.is_open() || self.niri.window_mru_ui.is_open() {
            return;
        }

        let handle = self.niri.seat.get_touch().unwrap();

        if !Self::touch_can_become_swipe(&handle) {
            return;
        }

        let Some((output, _)) = self.niri.output_under(pos) else {
            return;
        };
        let output = output.clone();

        // The focus stays where it was.
        self.niri.pending_touch_focus = None;

        // Take the touch points away from the clients. Smithay only cancels those that had events
        // since the last frame, so make some.
        for (&slot, &location) in &points {
            let under = self.niri.contents_under(location);
            handle.motion(
                self,
                under.surface,
                &TouchMotionEvent {
                    slot,
                    location,
                    time,
                },
            );
        }
        handle.cancel(self);

        let start_data = TouchGrabStartData {
            focus: None,
            slot,
            location: pos,
        };
        let grab = TouchSwipeGrab::new(start_data, output, points);
        handle.set_grab(self, grab, serial);
    }

    fn on_touch_up<I: InputBackend>(&mut self, evt: I::TouchUpEvent) {
        let Some(handle) = self.niri.seat.get_touch() else {
            return;
        };
        let slot = evt.slot();

        self.niri.touch_points.remove(&slot);
        // Focus before sending the up event, so that the client reacts to it already focused.
        self.niri.apply_pending_touch_focus();

        if let Some(capture) = self.niri.screenshot_ui.pointer_up(Some(slot)) {
            if capture {
                self.confirm_screenshot(true);
            } else {
                self.niri.queue_redraw_all();
            }
        }

        let serial = SERIAL_COUNTER.next_serial();
        handle.up(
            self,
            &UpEvent {
                slot,
                serial,
                time: evt.time(),
            },
        )
    }
    fn on_touch_motion<I: InputBackend>(&mut self, evt: I::TouchMotionEvent) {
        let Some(handle) = self.niri.seat.get_touch() else {
            return;
        };
        let Some(pos) = self.compute_touch_location(&evt) else {
            return;
        };
        let pos = self.niri.unzoom_screen_pos(pos);
        let slot = evt.slot();

        if let Some(point) = self.niri.touch_points.get_mut(&slot) {
            *point = pos;
        }

        if let Some(output) = self.niri.screenshot_ui.selection_output().cloned() {
            let geom = self.niri.global_space.output_geometry(&output).unwrap();
            let point = (pos - geom.loc.to_f64())
                .to_physical(output.current_scale().fractional_scale())
                .to_i32_round::<i32>();

            self.niri.screenshot_ui.pointer_motion(point, Some(slot));
            self.niri.queue_redraw(&output);
        }

        let under = self.niri.contents_under(pos);
        handle.motion(
            self,
            under.surface,
            &TouchMotionEvent {
                slot,
                location: pos,
                time: evt.time(),
            },
        );

        // If the client started moving or resizing its window, or a DnD, then this touch is not
        // going to become a swipe.
        if self.niri.pending_touch_focus.is_some() && !Self::touch_can_become_swipe(&handle) {
            self.niri.apply_pending_touch_focus();
        }

        // Inform the layout of an ongoing DnD operation.
        let is_dnd_grab = handle
            .with_grab(|_, grab| Self::is_dnd_grab(grab.as_any()))
            .unwrap_or(false);
        if is_dnd_grab {
            if let Some((output, pos_within_output)) = self.niri.output_under(pos) {
                let output = output.clone();
                self.niri.layout.dnd_update(output, pos_within_output);
            }
        }
    }
    fn on_touch_frame<I: InputBackend>(&mut self, _evt: I::TouchFrameEvent) {
        let Some(handle) = self.niri.seat.get_touch() else {
            return;
        };
        handle.frame(self);
    }
    fn on_touch_cancel<I: InputBackend>(&mut self, _evt: I::TouchCancelEvent) {
        self.niri.touch_points.clear();
        self.niri.pending_touch_focus = None;

        let Some(handle) = self.niri.seat.get_touch() else {
            return;
        };
        handle.cancel(self);
    }

    fn on_switch_toggle<I: InputBackend>(&mut self, evt: I::SwitchToggleEvent) {
        let Some(switch) = evt.switch() else {
            return;
        };

        if switch == Switch::Lid {
            let is_closed = evt.state() == SwitchState::On;
            trace!("lid switch {}", if is_closed { "closed" } else { "opened" });
            self.set_lid_closed(is_closed);
        }

        let action = {
            let bindings = &self.niri.config.borrow().switch_events;
            find_configured_switch_action(bindings, switch, evt.state())
        };

        if let Some(action) = action {
            self.do_action(action, true, evt.time());
        }
    }

    pub fn is_dnd_grab(grab: &dyn Any) -> bool {
        // Normal DnD
        grab.is::<DnDGrab<Self, WlDataSource, WlSurface>>()
            // Null-source DnD: weston-dnd --self-only
            || grab.is::<DnDGrab<Self, WlSurface, WlSurface>>()
    }

    fn grab_can_be_cancelled_with_esc(grab: &(dyn PointerGrab<State> + 'static)) -> bool {
        let grab = grab.as_any();

        grab.is::<PickWindowGrab>() || grab.is::<PickColorGrab>() || Self::is_dnd_grab(grab)
    }

    /// Updates focus according to the focus-on-type-in-overview layer rule.
    ///
    /// `keysym` is the modified keysym that just got pressed.
    ///
    /// Returns `true` if some surface got focused.
    fn handle_focus_on_type_in_overview(&mut self, keysym: Option<Keysym>) -> bool {
        /// Checks whether the key should trigger focus-on-type.
        ///
        /// This check notably excludes Compose and dead keys:
        ///
        /// - They are normally handled by the IME, and an IME cannot work with this focus-on-type
        ///   implementation since it requires the surface to be focused.
        /// - Among toolkits that can handle them without an IME, GTK has that disabled by default,
        ///   and Qt has a bug where it drops the first Compose or dead key (the one that arrives
        ///   right after wl_keyboard.enter).
        /// - Dead keys are a bit annoying to check for as there's not a ready-made function for
        ///   that in xkb.
        /// - This only concerns the very first typed key, and it is very unlikely that the user
        ///   wants to start their type to search with a dead key.
        fn is_typed_keysym(keysym: Keysym) -> bool {
            keysym.key_char().is_some_and(|c| !c.is_ascii_control())
        }

        if !self.niri.keyboard_focus.is_overview() {
            return false;
        }

        if !keysym.is_some_and(is_typed_keysym) {
            return false;
        }

        // Find the surface to focus.
        //
        // The focus is on the overview, so we know there are no exclusive or grabbing
        // layer surfaces.
        let Some(surface) = self.niri.layout.active_output().and_then(|output| {
            let layers = layer_map_for_output(output);

            // The order matches how update_keyboard_focus() generally works.
            let overlay = layers.layers_on(Layer::Overlay).rev();
            let top = layers.layers_on(Layer::Top).rev();
            let surface = overlay.chain(top).find(|surface| {
                if surface.cached_state().keyboard_interactivity
                    != wlr_layer::KeyboardInteractivity::OnDemand
                {
                    return false;
                }

                self.niri
                    .mapped_layer_surfaces
                    .get(surface)
                    .is_some_and(|mapped| mapped.rules().focus_on_type_in_overview)
            });
            surface.cloned()
        }) else {
            return false;
        };

        self.niri.layer_shell_on_demand_focus = Some(surface);
        true
    }
}

impl Niri {
    fn cancel_interrupted_release_binds(&mut self) {
        retain_press_binds(&mut self.pending_release_binds);
        retain_press_binds(&mut self.pending_mouse_release_binds);
        retain_press_binds(&mut self.pending_tablet_release_binds);
    }

    /// Returns output and workspace index for a workspace reference.
    ///
    /// The output is `None` if it matches the active output (because in this case, no cross-output
    /// movement is necessary).
    ///
    /// Returns `None` if the reference doesn't match any workspace.
    fn resolve_workspace_reference(
        &self,
        reference: WorkspaceReference,
    ) -> Option<(Option<Output>, usize)> {
        let (mut output, index) = self.find_output_and_workspace_index(reference)?;
        if let Some(active) = self.layout.active_output() {
            if output.as_ref() == Some(active) {
                // No cross-output window movement is necessary.
                output = None;
            }
        }

        Some((output, index))
    }
}

fn retain_press_binds<K>(binds: &mut HashMap<K, Bind>) {
    binds.retain(|_, bind| bind.has_press());
}

fn released_key_intercept_result(
    suppressed_keys: &mut HashSet<Keycode>,
    pending_release_binds: &mut HashMap<Keycode, Bind>,
    key_code: Keycode,
) -> ShouldInterceptResult {
    let bind = pending_release_binds.remove(&key_code);
    let suppressed = suppressed_keys.remove(&key_code);

    bind_intercept_result(bind, !suppressed)
}

fn bind_intercept_result(bind: Option<Bind>, forward: bool) -> ShouldInterceptResult {
    match (bind, forward) {
        (Some(bind), true) => ShouldInterceptResult::ForwardAndHandle(bind),
        (Some(bind), false) => ShouldInterceptResult::InterceptAndHandle(bind),
        (None, true) => ShouldInterceptResult::Forward,
        (None, false) => ShouldInterceptResult::InterceptOnly,
    }
}

fn is_bind_on_cooldown(bind: &Bind, cooldown_timers: &HashMap<Key, RegistrationToken>) -> bool {
    bind.cooldown.is_some() && cooldown_timers.contains_key(&bind.key)
}

/// Checks whether the key should be intercepted, and tracks the presses of intercepted keys.
///
/// An intercepted key press is recorded in `suppressed_keys`, which prevents its release from
/// being forwarded to clients. If the matching bind has a release action, the bind is also
/// recorded in `pending_release_binds`, so that its release action triggers when the key is
/// released, regardless of the modifiers held at that point.
///
/// A release action only triggers if the bind's modifiers matched when the key was pressed.
///
/// A release-only bind is cancelled by other input before this runs; see
/// `cancel_interrupted_release_binds()`. A bind with a press action always runs its release action.
///
/// A bind with `pass-through` still runs its actions, but also forwards the presses and releases to
/// clients.
///
/// A bind whose press action is rate-limited by its cooldown is skipped entirely:
/// No action runs, and no release action is recorded.
fn should_intercept_key<'a>(
    suppressed_keys: &mut HashSet<Keycode>,
    pending_release_binds: &mut HashMap<Keycode, Bind>,
    cooldown_timers: &HashMap<Key, RegistrationToken>,
    bindings: impl Iterator<Item = &'a Bind> + Clone,
    mod_key: ModKey,
    key_code: Keycode,
    modified: Option<Keysym>,
    raw: &[Keysym],
    pressed: bool,
    mods: Modifiers,
    disable_power_key_handling: bool,
    is_inhibiting_shortcuts: bool,
    is_locked: bool,
    is_in_screenshot: bool,
) -> ShouldInterceptResult {
    // A release never runs a press action, so its result depends only on the bind recorded when
    // the key was pressed, and on whether that press was suppressed.
    if !pressed {
        return released_key_intercept_result(suppressed_keys, pending_release_binds, key_code);
    }

    let bind = find_bind(
        bindings,
        mod_key,
        modified,
        raw,
        mods,
        disable_power_key_handling,
    );
    // If we don't have a bind, forward the key.
    let Some(bind) = bind else {
        return ShouldInterceptResult::Forward;
    };

    // When inhibiting shortcuts, forward the key.
    if is_inhibiting_shortcuts && bind.allow_inhibiting {
        return ShouldInterceptResult::Forward;
    }

    // If the bind is not allowed when locked, forward the key.
    //
    // This early return is not necessary to prevent the action from running because
    // allow_when_locked is also checked in handle_bind() (this is required for key repeat).
    // However, especially with the GlobalShortcuts portal, it's quite easy to bind single letter
    // keys. This forward lets them work to type on the lock screen so the user isn't locked out.
    if is_locked && !bind_allowed_when_locked(&bind, true) {
        return ShouldInterceptResult::Forward;
    }

    // By default we intercept the key which hides both the press and release from clients.
    // Clients still learn about the modifier state via `advertise_modifier_state()`.
    //
    // Release-only binds are not intercepted by default so that bindings like `Ctrl+Alt`
    // do not break application shortcuts.
    let forward = bind.pass_through.unwrap_or(!bind.has_press());
    if !forward {
        suppressed_keys.insert(key_code);
    }

    if should_record_release_bind(&bind, is_locked, is_in_screenshot, cooldown_timers) {
        pending_release_binds.insert(key_code, bind.clone());
    }

    // We need to check cooldown here matching the check in should_record_release_bind() above.
    // Otherwise, a bind on cooldown would start repeat, which would then trigger its press action
    // without recording the corresponding release action.
    //
    // Another (arguably more correct) way would be to ensure a pending release bind when running
    // key repeat. If that's implemented, this condition can be simplified.
    let run_press_action = bind.has_press() && !is_bind_on_cooldown(&bind, cooldown_timers);

    bind_intercept_result(run_press_action.then_some(bind), forward)
}

fn find_bind<'a, I: Iterator<Item = &'a Bind> + Clone>(
    bindings: I,
    mod_key: ModKey,
    modified: Option<Keysym>,
    raw: &[Keysym],
    mods: Modifiers,
    disable_power_key_handling: bool,
) -> Option<Bind> {
    let _span = tracy_client::span!("find_bind");

    use keysyms::*;

    // Handle hardcoded binds.
    #[allow(non_upper_case_globals)] // wat
    let hardcoded_action = match modified.map_or(KEY_NoSymbol, Keysym::raw) {
        modified @ KEY_XF86Switch_VT_1..=KEY_XF86Switch_VT_12 => {
            let vt = (modified - KEY_XF86Switch_VT_1 + 1) as u8;
            Some(Action::ChangeVt(vt))
        }
        KEY_XF86PowerOff if !disable_power_key_handling => Some(Action::PowerKeySuspend),
        _ => None,
    };

    if let Some(action) = hardcoded_action {
        return Some(Bind {
            key: Key {
                // Not entirely correct but it doesn't matter in how we currently use it.
                trigger: Trigger::Keysym(modified.unwrap()),
                modifiers: Modifiers::empty(),
            },
            action: BoundAction::Press(action),
            // Repeating VT switches and power off doesn't make sense (and it actually happens on
            // FreeBSD where it doesn't get released and ends up broken).
            repeat: false,
            pass_through: None,
            cooldown: None,
            allow_when_locked: false,
            // In a worst-case scenario, the user has no way to unlock the compositor and a
            // misbehaving client has a keyboard shortcuts inhibitor, "jailing" the user.
            // The user must always be able to change VTs to recover from such a situation.
            // It also makes no sense to inhibit the default power key handling.
            // Hardcoded binds must never be inhibited.
            allow_inhibiting: false,
            hotkey_overlay_title: None,
        });
    }

    // A modifier key can trigger binds bound as the compositor mod key (`Mod`), by its own keysym
    // (like `Alt_L`), or as the modifier itself (like `Alt`). Return the first bind that matches.
    let find = |mut bindings: I, key: Keysym| {
        bindings
            .find(|bind| {
                let bind_trigger = bind.key.trigger;
                // Check that the bind modifiers match the held modifiers.
                //
                // Pass the bind's trigger itself since we'll check the trigger match below.
                // (Note that this means mod_key is not properly checked when it matches the
                // trigger.)
                if !bind_matches_trigger(bind, bind_trigger, mod_key, mods) {
                    return false;
                }

                // Binds that consist only of generic modifiers can be hit in any order (trigger key
                // does not have to be the last). This is consistent with how these types of binds
                // work elsewhere.
                //
                // For example:
                // - Alt + Shift to switch keyboard layout on Windows
                // - Ctrl + Alt to show inlay hints in VSCode
                if bind_trigger.is_generic_modifier() {
                    // Bind trigger matching compositor mod isn't properly checked above.
                    // Check it here.
                    if (bind_trigger == Trigger::CompositorMod
                        || bind_trigger == Trigger::Modifier(mod_key))
                        && !mods.contains(mod_key.to_modifiers())
                    {
                        return false;
                    }

                    // Check that the key we pressed is one of the bind modifiers.
                    let mut raw_mods = Trigger::Keysym(key).implied_modifier();
                    if mod_key.matches_keysym(key) {
                        raw_mods |= Modifiers::COMPOSITOR;
                    }
                    return !raw_mods.is_empty() && bind.key.modifiers.intersects(raw_mods);
                }

                // Modifier-only binds can be written in several ways:
                // - `Mod { quit; }` - Trigger::CompositorMod
                // - `Super { quit; }` - Trigger::Modifier(_)
                // - `Super_L { quit; }` - Trigger::Keysym(_)
                //
                // These only matter for keyboard keys and not for mouse or others. So, check them
                // here.
                trigger_matches_keysym(bind_trigger, key, mod_key)
            })
            .cloned()
    };

    let mut keys = modified.into_iter().chain(raw.iter().copied());
    keys.find_map(|key| find(bindings.clone(), key))
}

fn trigger_matches_keysym(trigger: Trigger, key: Keysym, mod_key: ModKey) -> bool {
    match trigger {
        Trigger::CompositorMod => mod_key.matches_keysym(key),
        Trigger::Keysym(keysym) => keysym == key,
        Trigger::Modifier(modifier) => modifier.matches_keysym(key),
        _ => false,
    }
}

/// Finds the configured bind for a trigger and held modifiers.
///
/// Returns the first bind with this exact trigger whose modifiers match, so overlapping binds
/// like `Mod+Q` and `Super+Q` are resolved by definition order.
fn find_configured_bind<'a>(
    bindings: impl IntoIterator<Item = &'a Bind>,
    mod_key: ModKey,
    trigger: Trigger,
    mods: ModifiersState,
) -> Option<Bind> {
    let modifiers = modifiers_from_state(mods);

    bindings
        .into_iter()
        .find(|bind| bind_matches_trigger(bind, trigger, mod_key, modifiers))
        .cloned()
}

fn bind_matches_trigger(bind: &Bind, trigger: Trigger, mod_key: ModKey, mods: Modifiers) -> bool {
    if bind.key.trigger != trigger {
        return false;
    }

    let mut held_modifiers = mods;
    let mut required_modifiers = bind.key.modifiers;

    // Check if the trigger is the mod key itself, either as `Mod`, as its own keysym (like
    // `Super_L`), or as the modifier itself (like `Super`). If so, normalize the modifiers not
    // to need it.
    let trigger_is_mod_key = match trigger {
        Trigger::CompositorMod => true,
        Trigger::Modifier(modifier) => modifier == mod_key,
        Trigger::Keysym(keysym) => mod_key.matches_keysym(keysym),
        _ => false,
    };

    if trigger_is_mod_key {
        held_modifiers.remove(mod_key.to_modifiers());
        required_modifiers.remove(Modifiers::COMPOSITOR | mod_key.to_modifiers());
    } else {
        if held_modifiers.contains(mod_key.to_modifiers()) {
            held_modifiers |= Modifiers::COMPOSITOR;
        }
        if required_modifiers.contains(Modifiers::COMPOSITOR) {
            required_modifiers |= mod_key.to_modifiers();
        } else if required_modifiers.contains(mod_key.to_modifiers()) {
            required_modifiers |= Modifiers::COMPOSITOR;
        }
    }

    required_modifiers == held_modifiers
}

fn find_configured_switch_action(
    bindings: &SwitchBinds,
    switch: Switch,
    state: SwitchState,
) -> Option<Action> {
    let switch_action = match (switch, state) {
        (Switch::Lid, SwitchState::Off) => &bindings.lid_open,
        (Switch::Lid, SwitchState::On) => &bindings.lid_close,
        (Switch::TabletMode, SwitchState::Off) => &bindings.tablet_mode_off,
        (Switch::TabletMode, SwitchState::On) => &bindings.tablet_mode_on,
        _ => unreachable!(),
    };
    switch_action
        .as_ref()
        .map(|switch_action| Action::Spawn(switch_action.spawn.clone()))
}

fn modifiers_from_state(mods: ModifiersState) -> Modifiers {
    let mut modifiers = Modifiers::empty();
    if mods.ctrl {
        modifiers |= Modifiers::CTRL;
    }
    if mods.shift {
        modifiers |= Modifiers::SHIFT;
    }
    if mods.alt {
        modifiers |= Modifiers::ALT;
    }
    if mods.logo {
        modifiers |= Modifiers::SUPER;
    }
    if mods.iso_level3_shift {
        modifiers |= Modifiers::ISO_LEVEL3_SHIFT;
    }
    if mods.iso_level5_shift {
        modifiers |= Modifiers::ISO_LEVEL5_SHIFT;
    }
    modifiers
}

fn should_activate_monitors<I: InputBackend>(event: &InputEvent<I>) -> bool {
    match event {
        InputEvent::Keyboard { event } if event.state() == KeyState::Pressed => true,
        InputEvent::PointerButton { event } if event.state() == ButtonState::Pressed => true,
        InputEvent::PointerMotion { .. }
        | InputEvent::PointerMotionAbsolute { .. }
        | InputEvent::PointerAxis { .. }
        | InputEvent::GestureSwipeBegin { .. }
        | InputEvent::GesturePinchBegin { .. }
        | InputEvent::GestureHoldBegin { .. }
        | InputEvent::TouchDown { .. }
        | InputEvent::TouchMotion { .. }
        | InputEvent::TabletToolAxis { .. }
        | InputEvent::TabletToolProximity { .. }
        | InputEvent::TabletToolTip { .. }
        | InputEvent::TabletToolButton { .. } => true,
        // Ignore events like device additions and removals, key releases, gesture ends.
        _ => false,
    }
}

fn should_hide_hotkey_overlay<I: InputBackend>(event: &InputEvent<I>) -> bool {
    match event {
        InputEvent::Keyboard { event } if event.state() == KeyState::Pressed => true,
        InputEvent::PointerButton { event } if event.state() == ButtonState::Pressed => true,
        InputEvent::PointerAxis { .. }
        | InputEvent::GestureSwipeBegin { .. }
        | InputEvent::GesturePinchBegin { .. }
        | InputEvent::TouchDown { .. }
        | InputEvent::TouchMotion { .. }
        | InputEvent::TabletToolTip { .. }
        | InputEvent::TabletToolButton { .. } => true,
        _ => false,
    }
}

fn should_hide_exit_confirm_dialog<I: InputBackend>(event: &InputEvent<I>) -> bool {
    match event {
        InputEvent::Keyboard { event } if event.state() == KeyState::Pressed => true,
        InputEvent::PointerButton { event } if event.state() == ButtonState::Pressed => true,
        InputEvent::PointerAxis { .. }
        | InputEvent::GestureSwipeBegin { .. }
        | InputEvent::GesturePinchBegin { .. }
        | InputEvent::TouchDown { .. }
        | InputEvent::TouchMotion { .. }
        | InputEvent::TabletToolTip { .. }
        | InputEvent::TabletToolButton { .. } => true,
        _ => false,
    }
}

fn should_notify_activity<I: InputBackend>(event: &InputEvent<I>) -> bool {
    !matches!(
        event,
        InputEvent::DeviceAdded { .. } | InputEvent::DeviceRemoved { .. }
    )
}

fn should_reset_pointer_inactivity_timer<I: InputBackend>(event: &InputEvent<I>) -> bool {
    matches!(
        event,
        InputEvent::PointerAxis { .. }
            | InputEvent::PointerButton { .. }
            | InputEvent::PointerMotion { .. }
            | InputEvent::PointerMotionAbsolute { .. }
            | InputEvent::TabletToolAxis { .. }
            | InputEvent::TabletToolButton { .. }
            | InputEvent::TabletToolProximity { .. }
            | InputEvent::TabletToolTip { .. }
    )
}

fn mouse_trigger(button: Option<MouseButton>) -> Option<Trigger> {
    match button {
        Some(MouseButton::Left) => Some(Trigger::MouseLeft),
        Some(MouseButton::Right) => Some(Trigger::MouseRight),
        Some(MouseButton::Middle) => Some(Trigger::MouseMiddle),
        Some(MouseButton::Back) => Some(Trigger::MouseBack),
        Some(MouseButton::Forward) => Some(Trigger::MouseForward),
        _ => None,
    }
}

fn is_mouse_drag_action(action: &Action) -> bool {
    matches!(
        action,
        Action::MoveWindowInteractively
            | Action::ResizeWindowInteractively
            | Action::MoveViewOrSwitchWorkspaceInteractively
            | Action::PanWindowMirrorInteractively
            | Action::ZoomWindowMirrorInteractively
    )
}

fn overview_drag_bind_matches(
    bindings: &[Bind],
    mod_key: ModKey,
    trigger: Trigger,
    mods: ModifiersState,
    action: &Action,
) -> bool {
    find_configured_bind(
        bindings
            .iter()
            .filter(|bind| bind.press_action() == Some(action)),
        mod_key,
        trigger,
        mods,
    )
    .is_some()
        || bindings
            .iter()
            .any(|bind| bind.key.trigger == trigger && bind.press_action() == Some(action))
}

fn allowed_when_locked(action: &Action) -> bool {
    matches!(
        action,
        Action::ChangeVt(_)
            | Action::Suspend
            | Action::PowerKeySuspend
            | Action::PowerOffMonitors
            | Action::PowerOnMonitors
            | Action::SwitchLayout(_)
            | Action::ToggleKeyboardShortcutsInhibit
            | Action::ToggleTouchpad
            | Action::ToggleTouchscreenGestures
            | Action::EnableTouchscreenGestures
            | Action::DisableTouchscreenGestures
    )
}

fn bind_allowed_when_locked(bind: &Bind, pressed: bool) -> bool {
    if bind.allow_when_locked {
        return true;
    }

    match &bind.action {
        BoundAction::Press(action) | BoundAction::Release(action) => allowed_when_locked(action),
        BoundAction::Both { press, release } => {
            if pressed {
                allowed_when_locked(press) && allowed_when_locked(release)
            } else {
                // The press ran, so the release must run too.
                true
            }
        }
    }
}

fn should_record_release_bind(
    bind: &Bind,
    is_locked: bool,
    is_in_screenshot: bool,
    cooldown_timers: &HashMap<Key, RegistrationToken>,
) -> bool {
    if bind.has_press() && is_bind_on_cooldown(bind, cooldown_timers) {
        return false;
    }

    bind.has_release()
        && (!is_locked || bind_allowed_when_locked(bind, true))
        && (!is_in_screenshot || bind_allowed_during_screenshot(bind, true))
}

fn allowed_during_screenshot(action: &Action) -> bool {
    matches!(
        action,
        Action::Quit(_)
            | Action::ChangeVt(_)
            | Action::Suspend
            | Action::PowerKeySuspend
            | Action::PowerOffMonitors
            | Action::PowerOnMonitors
            | Action::ToggleTouchpad
            | Action::ToggleTouchscreenGestures
            | Action::EnableTouchscreenGestures
            | Action::DisableTouchscreenGestures
            // Intended for binds such as volume up/down, lock the screen, etc.
            | Action::Spawn(_)
            | Action::SpawnSh(_)
            // The screenshot UI can handle these.
            | Action::MoveColumnLeft(_)
            | Action::MoveColumnLeftOrToMonitorLeft
            | Action::MoveColumnRight(_)
            | Action::MoveColumnRightOrToMonitorRight
            | Action::MoveWindowUp(_)
            | Action::MoveWindowUpOrToWorkspaceUp
            | Action::MoveWindowDown(_)
            | Action::MoveWindowDownOrToWorkspaceDown
            | Action::MoveColumnToMonitorLeft
            | Action::MoveColumnToMonitorRight
            | Action::MoveColumnToMonitorUp
            | Action::MoveColumnToMonitorDown
            | Action::MoveColumnToMonitorPrevious
            | Action::MoveColumnToMonitorNext
            | Action::MoveColumnToMonitor(_)
            | Action::MoveWindowToMonitorLeft
            | Action::MoveWindowToMonitorRight
            | Action::MoveWindowToMonitorUp
            | Action::MoveWindowToMonitorDown
            | Action::MoveWindowToMonitorPrevious
            | Action::MoveWindowToMonitorNext
            | Action::MoveWindowToMonitor(_)
            | Action::SetWindowWidth(_)
            | Action::SetWindowHeight(_)
            | Action::SetColumnWidth(_)
            | Action::SetZoomLevel(_, _)
            | Action::ToggleZoomLock(_)
            // Screenshot UI's own actions.
            | Action::CancelScreenshot
            | Action::ConfirmScreenshot { .. }
            | Action::ScreenshotTogglePointer
    )
}

fn bind_allowed_during_screenshot(bind: &Bind, pressed: bool) -> bool {
    match &bind.action {
        BoundAction::Press(action) | BoundAction::Release(action) => {
            allowed_during_screenshot(action)
        }
        BoundAction::Both { press, release } => {
            if pressed {
                allowed_during_screenshot(press) && allowed_during_screenshot(release)
            } else {
                // The press ran, so the release must run too.
                true
            }
        }
    }
}

pub fn apply_libinput_settings(
    config: &niri_config::Input,
    device: &mut input::Device,
    touchpad_disabled_by_toggle: bool,
) {
    // According to Mutter code, this setting is specific to touchpads.
    let is_touchpad = device.config_tap_finger_count() > 0;
    if is_touchpad {
        let c = &config.touchpad;
        let is_off = c.off || touchpad_disabled_by_toggle;
        let _ = device.config_send_events_set_mode(if is_off {
            input::SendEventsMode::DISABLED
        } else if c.disabled_on_external_mouse {
            input::SendEventsMode::DISABLED_ON_EXTERNAL_MOUSE
        } else {
            input::SendEventsMode::ENABLED
        });
        let _ = device.config_tap_set_enabled(c.tap);
        let _ = device.config_dwt_set_enabled(c.dwt);
        let _ = device.config_dwtp_set_enabled(c.dwtp);
        let _ = device.config_tap_set_drag_lock_enabled(if c.drag_lock {
            input::DragLockState::EnabledTimeout
        } else {
            input::DragLockState::Disabled
        });
        let _ = device.config_scroll_set_natural_scroll_enabled(c.natural_scroll);
        let _ = device.config_accel_set_speed(c.accel_speed.0);
        let _ = device.config_left_handed_set(c.left_handed);
        let _ = device.config_middle_emulation_set_enabled(c.middle_emulation);

        if let Some(drag) = c.drag {
            let _ = device.config_tap_set_drag_enabled(drag);
        } else {
            let default = device.config_tap_default_drag_enabled();
            let _ = device.config_tap_set_drag_enabled(default);
        }

        if let Some(accel_profile) = c.accel_profile {
            let _ = device.config_accel_set_profile(accel_profile.into());
        } else if let Some(default) = device.config_accel_default_profile() {
            let _ = device.config_accel_set_profile(default);
        }

        if let Some(method) = c.scroll_method {
            let _ = device.config_scroll_set_method(method.into());

            if method == niri_config::ScrollMethod::OnButtonDown {
                if let Some(button) = c.scroll_button {
                    let _ = device.config_scroll_set_button(button);
                }
                let _ = device.config_scroll_set_button_lock(if c.scroll_button_lock {
                    input::ScrollButtonLockState::Enabled
                } else {
                    input::ScrollButtonLockState::Disabled
                });
            }
        } else if let Some(default) = device.config_scroll_default_method() {
            let _ = device.config_scroll_set_method(default);

            if default == input::ScrollMethod::OnButtonDown {
                if let Some(button) = c.scroll_button {
                    let _ = device.config_scroll_set_button(button);
                }
                let _ = device.config_scroll_set_button_lock(if c.scroll_button_lock {
                    input::ScrollButtonLockState::Enabled
                } else {
                    input::ScrollButtonLockState::Disabled
                });
            }
        }

        if let Some(tap_button_map) = c.tap_button_map {
            let _ = device.config_tap_set_button_map(tap_button_map.into());
        } else if let Some(default) = device.config_tap_default_button_map() {
            let _ = device.config_tap_set_button_map(default);
        }

        if let Some(method) = c.click_method {
            let _ = device.config_click_set_method(method.into());
        } else if let Some(default) = device.config_click_default_method() {
            let _ = device.config_click_set_method(default);
        }
    }

    // This is how Mutter tells apart mice.
    let mut is_trackball = false;
    let mut is_trackpoint = false;
    if let Some(udev_device) = unsafe { device.udev_device() } {
        if udev_device.property_value("ID_INPUT_TRACKBALL").is_some() {
            is_trackball = true;
        }
        if udev_device
            .property_value("ID_INPUT_POINTINGSTICK")
            .is_some()
        {
            is_trackpoint = true;
        }
    }

    let is_mouse = device.has_capability(input::DeviceCapability::Pointer)
        && !is_touchpad
        && !is_trackball
        && !is_trackpoint;
    if is_mouse {
        let c = &config.mouse;
        let _ = device.config_send_events_set_mode(if c.off {
            input::SendEventsMode::DISABLED
        } else {
            input::SendEventsMode::ENABLED
        });
        let _ = device.config_scroll_set_natural_scroll_enabled(c.natural_scroll);
        let _ = device.config_accel_set_speed(c.accel_speed.0);
        let _ = device.config_left_handed_set(c.left_handed);
        let _ = device.config_middle_emulation_set_enabled(c.middle_emulation);

        if let Some(accel_profile) = c.accel_profile {
            let _ = device.config_accel_set_profile(accel_profile.into());
        } else if let Some(default) = device.config_accel_default_profile() {
            let _ = device.config_accel_set_profile(default);
        }

        if let Some(method) = c.scroll_method {
            let _ = device.config_scroll_set_method(method.into());

            if method == niri_config::ScrollMethod::OnButtonDown {
                if let Some(button) = c.scroll_button {
                    let _ = device.config_scroll_set_button(button);
                }
                let _ = device.config_scroll_set_button_lock(if c.scroll_button_lock {
                    input::ScrollButtonLockState::Enabled
                } else {
                    input::ScrollButtonLockState::Disabled
                });
            }
        } else if let Some(default) = device.config_scroll_default_method() {
            let _ = device.config_scroll_set_method(default);

            if default == input::ScrollMethod::OnButtonDown {
                if let Some(button) = c.scroll_button {
                    let _ = device.config_scroll_set_button(button);
                }
                let _ = device.config_scroll_set_button_lock(if c.scroll_button_lock {
                    input::ScrollButtonLockState::Enabled
                } else {
                    input::ScrollButtonLockState::Disabled
                });
            }
        }
    }

    if is_trackball {
        let c = &config.trackball;
        let _ = device.config_send_events_set_mode(if c.off {
            input::SendEventsMode::DISABLED
        } else {
            input::SendEventsMode::ENABLED
        });
        let _ = device.config_scroll_set_natural_scroll_enabled(c.natural_scroll);
        let _ = device.config_accel_set_speed(c.accel_speed.0);
        let _ = device.config_middle_emulation_set_enabled(c.middle_emulation);
        let _ = device.config_left_handed_set(c.left_handed);

        if let Some(accel_profile) = c.accel_profile {
            let _ = device.config_accel_set_profile(accel_profile.into());
        } else if let Some(default) = device.config_accel_default_profile() {
            let _ = device.config_accel_set_profile(default);
        }

        if let Some(method) = c.scroll_method {
            let _ = device.config_scroll_set_method(method.into());

            if method == niri_config::ScrollMethod::OnButtonDown {
                if let Some(button) = c.scroll_button {
                    let _ = device.config_scroll_set_button(button);
                }
                let _ = device.config_scroll_set_button_lock(if c.scroll_button_lock {
                    input::ScrollButtonLockState::Enabled
                } else {
                    input::ScrollButtonLockState::Disabled
                });
            }
        } else if let Some(default) = device.config_scroll_default_method() {
            let _ = device.config_scroll_set_method(default);

            if default == input::ScrollMethod::OnButtonDown {
                if let Some(button) = c.scroll_button {
                    let _ = device.config_scroll_set_button(button);
                }
                let _ = device.config_scroll_set_button_lock(if c.scroll_button_lock {
                    input::ScrollButtonLockState::Enabled
                } else {
                    input::ScrollButtonLockState::Disabled
                });
            }
        }
    }

    if is_trackpoint {
        let c = &config.trackpoint;
        let _ = device.config_send_events_set_mode(if c.off {
            input::SendEventsMode::DISABLED
        } else {
            input::SendEventsMode::ENABLED
        });
        let _ = device.config_scroll_set_natural_scroll_enabled(c.natural_scroll);
        let _ = device.config_accel_set_speed(c.accel_speed.0);
        let _ = device.config_left_handed_set(c.left_handed);
        let _ = device.config_middle_emulation_set_enabled(c.middle_emulation);

        if let Some(accel_profile) = c.accel_profile {
            let _ = device.config_accel_set_profile(accel_profile.into());
        } else if let Some(default) = device.config_accel_default_profile() {
            let _ = device.config_accel_set_profile(default);
        }

        if let Some(method) = c.scroll_method {
            let _ = device.config_scroll_set_method(method.into());

            if method == niri_config::ScrollMethod::OnButtonDown {
                if let Some(button) = c.scroll_button {
                    let _ = device.config_scroll_set_button(button);
                }
                let _ = device.config_scroll_set_button_lock(if c.scroll_button_lock {
                    input::ScrollButtonLockState::Enabled
                } else {
                    input::ScrollButtonLockState::Disabled
                });
            }
        } else if let Some(default) = device.config_scroll_default_method() {
            let _ = device.config_scroll_set_method(default);

            if default == input::ScrollMethod::OnButtonDown {
                if let Some(button) = c.scroll_button {
                    let _ = device.config_scroll_set_button(button);
                }
                let _ = device.config_scroll_set_button_lock(if c.scroll_button_lock {
                    input::ScrollButtonLockState::Enabled
                } else {
                    input::ScrollButtonLockState::Disabled
                });
            }
        }
    }

    let is_tablet = device.has_capability(input::DeviceCapability::TabletTool);
    if is_tablet {
        let c = &config.tablet;
        let _ = device.config_send_events_set_mode(if c.off {
            input::SendEventsMode::DISABLED
        } else {
            input::SendEventsMode::ENABLED
        });

        #[rustfmt::skip]
        const IDENTITY_MATRIX: [f32; 6] = [
            1., 0., 0.,
            0., 1., 0.,
        ];

        let _ = device.config_calibration_set_matrix(
            c.calibration_matrix
                .as_deref()
                .and_then(|m| m.try_into().ok())
                .or(device.config_calibration_default_matrix())
                .unwrap_or(IDENTITY_MATRIX),
        );

        let _ = device.config_left_handed_set(c.left_handed);
    }

    let is_touch = device.has_capability(input::DeviceCapability::Touch);
    if is_touch {
        let c = &config.touch;
        let _ = device.config_send_events_set_mode(if c.off {
            input::SendEventsMode::DISABLED
        } else {
            input::SendEventsMode::ENABLED
        });

        #[rustfmt::skip]
        const IDENTITY_MATRIX: [f32; 6] = [
            1., 0., 0.,
            0., 1., 0.,
        ];

        let _ = device.config_calibration_set_matrix(
            c.calibration_matrix
                .as_deref()
                .and_then(|m| m.try_into().ok())
                .or(device.config_calibration_default_matrix())
                .unwrap_or(IDENTITY_MATRIX),
        );
    }
}

pub fn mods_with_binds(mod_key: ModKey, binds: &Binds, triggers: &[Trigger]) -> HashSet<Modifiers> {
    let mut rv = HashSet::new();
    for bind in &binds.0 {
        if !triggers.contains(&bind.key.trigger) {
            continue;
        }

        let mut mods = bind.key.modifiers;
        if mods.contains(Modifiers::COMPOSITOR) {
            mods.remove(Modifiers::COMPOSITOR);
            mods.insert(mod_key.to_modifiers());
        }

        rv.insert(mods);
    }

    rv
}

pub fn mods_with_mouse_binds(mod_key: ModKey, binds: &Binds) -> HashSet<Modifiers> {
    mods_with_binds(
        mod_key,
        binds,
        &[
            Trigger::MouseLeft,
            Trigger::MouseRight,
            Trigger::MouseMiddle,
            Trigger::MouseBack,
            Trigger::MouseForward,
        ],
    )
}

pub fn mods_with_tablet_binds(mod_key: ModKey, binds: &Binds) -> HashSet<Modifiers> {
    let mut rv = HashSet::new();
    for bind in &binds.0 {
        if !matches!(
            bind.key.trigger,
            Trigger::TabletPress | Trigger::TabletButton(_)
        ) {
            continue;
        }

        let mut mods = bind.key.modifiers;
        if mods.contains(Modifiers::COMPOSITOR) {
            mods.remove(Modifiers::COMPOSITOR);
            mods.insert(mod_key.to_modifiers());
        }

        rv.insert(mods);
    }

    rv
}

pub fn mods_with_horizontal_wheel_binds(mod_key: ModKey, binds: &Binds) -> HashSet<Modifiers> {
    mods_with_binds(
        mod_key,
        binds,
        &[Trigger::WheelScrollLeft, Trigger::WheelScrollRight],
    )
}

pub fn mods_with_vertical_wheel_binds(mod_key: ModKey, binds: &Binds) -> HashSet<Modifiers> {
    mods_with_binds(
        mod_key,
        binds,
        &[Trigger::WheelScrollUp, Trigger::WheelScrollDown],
    )
}

pub fn mods_with_finger_scroll_binds(mod_key: ModKey, binds: &Binds) -> HashSet<Modifiers> {
    mods_with_binds(
        mod_key,
        binds,
        &[
            Trigger::TouchpadScrollUp,
            Trigger::TouchpadScrollDown,
            Trigger::TouchpadScrollLeft,
            Trigger::TouchpadScrollRight,
        ],
    )
}

fn grab_allows_hot_corner(grab: &(dyn PointerGrab<State> + 'static)) -> bool {
    let grab = grab.as_any();

    // We lean on the blocklist approach here since it's not a terribly big deal if hot corner
    // works where it shouldn't, but it could prevent some workflows if the hot corner doesn't work
    // when it should.
    //
    // Some notable grabs not mentioned here:
    // - DnDGrab allows hot corner to DnD across workspaces.
    // - ClickGrab keeps pointer focus on the window, so the hot corner doesn't trigger.
    // - Touch grabs: touch doesn't trigger the hot corner.
    if grab.is::<MirrorViewGrab>() || grab.is::<ResizeGrab>() || grab.is::<SpatialMovementGrab>() {
        return false;
    }

    if let Some(grab) = grab.downcast_ref::<MoveGrab>() {
        // Window move allows hot corner to DnD across workspaces.
        if !grab.is_move() {
            return false;
        }
    }

    true
}

fn hardcoded_overview_binds<'a>() -> impl Iterator<Item = &'a Bind> + Clone {
    const fn bind(key: Keysym, action: Action, repeat: bool) -> Bind {
        Bind {
            key: Key {
                trigger: Trigger::Keysym(key),
                modifiers: Modifiers::empty(),
            },
            action: BoundAction::Press(action),
            repeat,
            pass_through: None,
            cooldown: None,
            allow_when_locked: false,
            allow_inhibiting: false,
            hotkey_overlay_title: None,
        }
    }

    const BINDS: &[Bind] = &[
        bind(Keysym::Escape, Action::ToggleOverview, false),
        bind(Keysym::Return, Action::ToggleOverview, false),
        bind(Keysym::Left, Action::FocusColumnLeft, true),
        bind(Keysym::Right, Action::FocusColumnRight, true),
        bind(Keysym::Up, Action::FocusWindowOrWorkspaceUp, true),
        bind(Keysym::Down, Action::FocusWindowOrWorkspaceDown, true),
    ];

    BINDS.iter()
}

/// Returns an iterator over bindings.
///
/// Includes dynamically populated bindings like the MRU UI.
fn make_binds_iter<'a>(
    config: &'a Config,
    screenshot_ui: &'a ScreenshotUi,
    mru: &'a mut WindowMruUi,
    hotkeys: &'a XxHotkeyManagerState,
    #[cfg(feature = "dbus")] global_shortcuts: &'a GlobalShortcutsPortalBinds,
    overview_focused: bool,
    mods: Modifiers,
) -> impl Iterator<Item = &'a Bind> + Clone {
    let general_binds = config.binds.0.iter();

    // Figure out the binds to use depending on whether the MRU is enabled and/or open.
    let general_binds = (!mru.is_open()).then_some(general_binds);
    let general_binds = general_binds.into_iter().flatten();

    let mru_binds =
        (config.recent_windows.on || mru.is_open()).then_some(config.recent_windows.binds.iter());
    let mru_binds = mru_binds.into_iter().flatten();

    let mru_open_binds = mru.is_open().then(|| mru.opened_bindings(mods));
    let mru_open_binds = mru_open_binds.into_iter().flatten();

    // Screenshot UI binds already disable themselves when it's closed.
    let screenshot_binds = screenshot_ui.binds();

    let overview_binds = overview_focused
        .then(hardcoded_overview_binds)
        .into_iter()
        .flatten();

    // The precedence is screenshot UI, then general, then MRU binds.
    let all_binds = screenshot_binds
        .chain(general_binds)
        .chain(mru_binds)
        .chain(mru_open_binds)
        .chain(overview_binds);

    // Binds requested by clients go last: the GlobalShortcuts portal, then xx-hotkey.
    // GlobalShortcuts is prioritized as it has a higher visibility and consent from the user.
    #[cfg(feature = "dbus")]
    let all_binds = all_binds.chain(global_shortcuts.binds());
    let all_binds = all_binds.chain(hotkeys.binds());

    all_binds
}

fn toggle_block_out_window(
    layout: &mut crate::layout::Layout<Mapped>,
    window: crate::window::mapped::MappedId,
) {
    let Some((source_id, block_out)) = layout
        .windows()
        .find(|(_, mapped)| mapped.id() == window)
        .map(|(_, mapped)| (mapped.source_id(), !mapped.is_block_out()))
    else {
        return;
    };

    // Mirrors show the same surface, so the source window and all of its mirrors must be
    // toggled together, otherwise the content stays visible through one of them.
    layout.with_windows_mut(|mapped, _| {
        if mapped.source_id() == source_id {
            mapped.set_block_out_window_override(block_out);
        }
    });
}

/// Whether a pointer move must be stopped to keep a confined pointer inside its surface/region.
///
/// Only the confining window's explicit `cursor-capture false` lets the pointer escape; without a
/// rule (`None`) the standard pointer confinement applies.
fn confined_pointer_move_should_be_prevented(
    source_window_captures_cursor: Option<bool>,
    stays_on_focused_surface: bool,
    stays_within_region: bool,
) -> bool {
    if source_window_captures_cursor == Some(false) {
        return false;
    }

    !stays_on_focused_surface || !stays_within_region
}

/// Returns whether the config has a bind that takes precedence over a client bind with this key.
pub fn has_bind_shadowing_xx_hotkey(
    config: &Config,
    #[cfg(feature = "dbus")] global_shortcuts: &GlobalShortcutsPortalBinds,
    mod_key: ModKey,
    key: Key,
) -> bool {
    let recent_windows = &config.recent_windows;
    let mru_binds = recent_windows.on.then_some(recent_windows.binds.iter());
    let binds = config.binds.0.iter().chain(mru_binds.into_iter().flatten());

    #[cfg(feature = "dbus")]
    let binds = binds.chain(global_shortcuts.binds());

    let mut binds = binds;

    match key.trigger {
        Trigger::Keysym(keysym) => find_bind(
            binds,
            mod_key,
            Some(keysym),
            &[],
            key.modifiers,
            config.input.disable_power_key_handling,
        )
        .is_some(),
        trigger => binds.any(|bind| bind_matches_trigger(bind, trigger, mod_key, key.modifiers)),
    }
}

#[cfg(test)]
mod tests {
    use smithay::backend::input::{TabletToolCapabilities, TabletToolDescriptor, TabletToolType};
    use smithay::utils::{Point, SERIAL_COUNTER};

    use super::*;
    use crate::tests::Fixture;

    fn set_up_window() -> Fixture {
        let mut f = Fixture::new();
        f.add_output(1, (1920, 1080));

        let id = f.add_client();
        let window = f.client(id).create_window();
        let surface = window.surface.clone();
        window.commit();
        f.roundtrip(id);

        let window = f.client(id).window(&surface);
        window.attach_new_buffer();
        window.set_size(100, 100);
        window.ack_last_and_commit();
        f.double_roundtrip(id);

        f
    }

    const CLOSE_KEYSYM: Keysym = Keysym::q;
    const CLOSE_KEY_CODE: Keycode = Keycode::new(CLOSE_KEYSYM.raw());
    struct TestState {
        disable_power_key_handling: bool,
        is_inhibiting: bool,
        is_locked: bool,
        is_in_screenshot: bool,
        suppressed_keys: HashSet<Keycode>,
        pending_release_binds: HashMap<Keycode, Bind>,
        cooldown_timers: HashMap<Key, RegistrationToken>,
    }

    fn create_test_state() -> TestState {
        TestState {
            disable_power_key_handling: false,
            is_inhibiting: false,
            is_locked: false,
            is_in_screenshot: false,
            suppressed_keys: HashSet::new(),
            pending_release_binds: HashMap::new(),
            cooldown_timers: HashMap::new(),
        }
    }

    /// Returns a bind with the given trigger, modifiers, and action, and default flags.
    fn bind(trigger: Trigger, modifiers: Modifiers, action: BoundAction) -> Bind {
        Bind {
            key: Key { trigger, modifiers },
            action,
            repeat: false,
            pass_through: None,
            cooldown: None,
            allow_when_locked: false,
            allow_inhibiting: true,
            hotkey_overlay_title: None,
        }
    }

    /// Returns a `Mod+Q` bind with the given action and default flags.
    fn close_bind(action: BoundAction) -> Bind {
        bind(Trigger::Keysym(CLOSE_KEYSYM), Modifiers::COMPOSITOR, action)
    }

    /// Processes a press of the `Mod+Q` bind that the tests are written with.
    fn press_close_key(
        state: &mut TestState,
        bindings: &Binds,
        mods: Modifiers,
    ) -> ShouldInterceptResult {
        process_close_key(state, bindings, mods, KeyState::Pressed)
    }

    /// Processes a release of the `Mod+Q` bind that the tests are written with.
    fn release_close_key(
        state: &mut TestState,
        bindings: &Binds,
        mods: Modifiers,
    ) -> ShouldInterceptResult {
        process_close_key(state, bindings, mods, KeyState::Released)
    }

    fn process_close_key(
        state: &mut TestState,
        bindings: &Binds,
        mods: Modifiers,
        key_state: KeyState,
    ) -> ShouldInterceptResult {
        let pressed = key_state == KeyState::Pressed;

        if pressed {
            retain_press_binds(&mut state.pending_release_binds);
        }

        should_intercept_key(
            &mut state.suppressed_keys,
            &mut state.pending_release_binds,
            &state.cooldown_timers,
            bindings.0.iter(),
            ModKey::Super,
            CLOSE_KEY_CODE,
            Some(CLOSE_KEYSYM),
            &[],
            pressed,
            mods,
            state.disable_power_key_handling,
            state.is_inhibiting,
            state.is_locked,
            state.is_in_screenshot,
        )
    }

    macro_rules! assert_matches {
        ($expression:expr, $pattern:pat) => {
            let value = $expression;
            assert!(
                matches!(value, $pattern),
                "Expected {:?} to match {}",
                value,
                stringify!($pattern)
            );
        };
    }

    #[test]
    fn comp_mod_handling() {
        let bindings = Binds(vec![
            bind(
                Trigger::Keysym(Keysym::q),
                Modifiers::COMPOSITOR,
                BoundAction::Press(Action::CloseWindow),
            ),
            bind(
                Trigger::Keysym(Keysym::h),
                Modifiers::SUPER,
                BoundAction::Press(Action::FocusColumnLeft),
            ),
            bind(
                Trigger::Keysym(Keysym::j),
                Modifiers::empty(),
                BoundAction::Press(Action::FocusWindowDown),
            ),
            bind(
                Trigger::Keysym(Keysym::k),
                Modifiers::COMPOSITOR | Modifiers::SUPER,
                BoundAction::Press(Action::FocusWindowUp),
            ),
            bind(
                Trigger::Keysym(Keysym::l),
                Modifiers::SUPER | Modifiers::ALT,
                BoundAction::Press(Action::FocusColumnRight),
            ),
            bind(
                Trigger::Keysym(Keysym::Super_L),
                Modifiers::empty(),
                BoundAction::Release(Action::ToggleOverview),
            ),
        ]);

        assert_eq!(
            find_configured_bind(
                &bindings.0,
                ModKey::Super,
                Trigger::Keysym(Keysym::q),
                ModifiersState {
                    logo: true,
                    ..Default::default()
                },
            )
            .as_ref(),
            Some(&bindings.0[0])
        );
        assert_eq!(
            find_configured_bind(
                &bindings.0,
                ModKey::Super,
                Trigger::Keysym(Keysym::q),
                ModifiersState::default(),
            ),
            None,
        );

        assert_eq!(
            find_configured_bind(
                &bindings.0,
                ModKey::Super,
                Trigger::Keysym(Keysym::h),
                ModifiersState {
                    logo: true,
                    ..Default::default()
                },
            )
            .as_ref(),
            Some(&bindings.0[1])
        );
        assert_eq!(
            find_configured_bind(
                &bindings.0,
                ModKey::Super,
                Trigger::Keysym(Keysym::h),
                ModifiersState::default(),
            ),
            None,
        );

        assert_eq!(
            find_configured_bind(
                &bindings.0,
                ModKey::Super,
                Trigger::Keysym(Keysym::j),
                ModifiersState {
                    logo: true,
                    ..Default::default()
                },
            ),
            None,
        );
        assert_eq!(
            find_configured_bind(
                &bindings.0,
                ModKey::Super,
                Trigger::Keysym(Keysym::j),
                ModifiersState::default(),
            )
            .as_ref(),
            Some(&bindings.0[2])
        );

        assert_eq!(
            find_configured_bind(
                &bindings.0,
                ModKey::Super,
                Trigger::Keysym(Keysym::k),
                ModifiersState {
                    logo: true,
                    ..Default::default()
                },
            )
            .as_ref(),
            Some(&bindings.0[3])
        );
        assert_eq!(
            find_configured_bind(
                &bindings.0,
                ModKey::Super,
                Trigger::Keysym(Keysym::k),
                ModifiersState::default(),
            ),
            None,
        );

        assert_eq!(
            find_configured_bind(
                &bindings.0,
                ModKey::Super,
                Trigger::Keysym(Keysym::l),
                ModifiersState {
                    logo: true,
                    alt: true,
                    ..Default::default()
                },
            )
            .as_ref(),
            Some(&bindings.0[4])
        );
        assert_eq!(
            find_configured_bind(
                &bindings.0,
                ModKey::Super,
                Trigger::Keysym(Keysym::l),
                ModifiersState {
                    logo: true,
                    ..Default::default()
                },
            ),
            None,
        );

        // A release-only bind is found the same as any other: what to do with it depends on the
        // event, not on the lookup.
        assert_eq!(
            find_configured_bind(
                &bindings.0,
                ModKey::Super,
                Trigger::Keysym(Keysym::Super_L),
                ModifiersState::default(),
            )
            .as_ref(),
            Some(&bindings.0[5])
        );
    }

    #[test]
    fn bind_allowed_when_locked_requires_both_actions_of_a_both_bind() {
        // A press could start something that its release would never undo, so both actions must be
        // allowed while locked.
        let both = |press, release| close_bind(BoundAction::Both { press, release });
        assert!(!bind_allowed_when_locked(
            &both(Action::Suspend, Action::CloseWindow),
            true
        ));
        assert!(!bind_allowed_when_locked(
            &both(Action::CloseWindow, Action::Suspend),
            true
        ));
        assert!(bind_allowed_when_locked(
            &both(Action::Suspend, Action::PowerOffMonitors),
            true
        ));
    }

    #[test]
    fn bind_allowed_when_locked_requires_only_the_single_action() {
        assert!(bind_allowed_when_locked(
            &close_bind(BoundAction::Press(Action::Suspend)),
            true
        ));
        assert!(!bind_allowed_when_locked(
            &close_bind(BoundAction::Press(Action::CloseWindow)),
            true
        ));
        assert!(bind_allowed_when_locked(
            &close_bind(BoundAction::Release(Action::Suspend)),
            false
        ));
        assert!(!bind_allowed_when_locked(
            &close_bind(BoundAction::Release(Action::CloseWindow)),
            false
        ));
    }

    #[test]
    fn bind_allowed_when_locked_always_allows_a_both_bind_release() {
        // The release only happens if its press ran, and the press required both actions to be
        // allowed, so the release is never blocked separately.
        let both = close_bind(BoundAction::Both {
            press: Action::Suspend,
            release: Action::CloseWindow,
        });
        assert!(bind_allowed_when_locked(&both, false));
    }

    #[test]
    fn allow_when_locked_allows_the_whole_bind() {
        let bind = |action| Bind {
            allow_when_locked: true,
            ..close_bind(action)
        };
        assert!(bind_allowed_when_locked(
            &bind(BoundAction::Press(Action::CloseWindow)),
            true
        ));
        assert!(bind_allowed_when_locked(
            &bind(BoundAction::Release(Action::CloseWindow)),
            false
        ));

        let both = bind(BoundAction::Both {
            press: Action::CloseWindow,
            release: Action::CenterColumn,
        });
        assert!(bind_allowed_when_locked(&both, true));
        assert!(bind_allowed_when_locked(&both, false));
    }

    #[test]
    fn locked_both_bind_does_not_run_its_press_when_its_release_is_not_allowed() {
        // `Mod+Q { press { suspend; } release { close-window; } }`: the press is allowed while
        // locked but the release isn't, so the press must not run, since nothing could undo it.
        let bindings = Binds(vec![close_bind(BoundAction::Both {
            press: Action::Suspend,
            release: Action::CloseWindow,
        })]);

        let mut state = TestState {
            is_locked: true,
            ..create_test_state()
        };
        let result = press_close_key(&mut state, &bindings, Modifiers::SUPER);

        // `handle_bind()` drops the press while locked, and nothing is recorded to undo.
        assert_matches!(result, ShouldInterceptResult::Forward);
        assert!(state.pending_release_binds.is_empty());

        let result = release_close_key(&mut state, &bindings, Modifiers::SUPER);
        assert_matches!(result, ShouldInterceptResult::Forward);
    }

    #[test]
    fn both_bind_release_recorded_while_unlocked_runs_while_locked() {
        // Its press action ran while unlocked, so the release must run later even if the screen got
        // locked in between.
        let bindings = Binds(vec![close_bind(BoundAction::Both {
            press: Action::Suspend,
            release: Action::CloseWindow,
        })]);

        let mut state = create_test_state();
        let result = press_close_key(&mut state, &bindings, Modifiers::SUPER);
        assert_matches!(result, ShouldInterceptResult::InterceptAndHandle(_));
        assert!(state.pending_release_binds.contains_key(&CLOSE_KEY_CODE));

        state.is_locked = true;
        let result = release_close_key(&mut state, &bindings, Modifiers::SUPER);
        assert_matches!(
            result,
            ShouldInterceptResult::InterceptAndHandle(Bind {
                action: BoundAction::Both {
                    release: Action::CloseWindow,
                    ..
                },
                ..
            })
        );
        assert!(state.pending_release_binds.is_empty());
    }

    #[test]
    fn release_only_bind_is_recorded_on_press_and_runs_on_release() {
        let bindings = Binds(vec![close_bind(BoundAction::Release(Action::CloseWindow))]);

        let mut state = create_test_state();
        let result = press_close_key(&mut state, &bindings, Modifiers::SUPER);
        assert_matches!(result, ShouldInterceptResult::Forward);
        assert!(state.pending_release_binds.contains_key(&CLOSE_KEY_CODE));

        let result = release_close_key(&mut state, &bindings, Modifiers::SUPER);
        assert_matches!(
            result,
            ShouldInterceptResult::ForwardAndHandle(Bind {
                action: BoundAction::Release(Action::CloseWindow),
                ..
            })
        );
        assert!(state.pending_release_binds.is_empty());
    }

    #[test]
    fn release_only_bind_allowed_while_locked_is_recorded_and_runs_while_locked() {
        let bindings = Binds(vec![Bind {
            allow_when_locked: true,
            ..close_bind(BoundAction::Release(Action::CloseWindow))
        }]);

        let mut state = TestState {
            is_locked: true,
            ..create_test_state()
        };
        let result = press_close_key(&mut state, &bindings, Modifiers::SUPER);
        assert_matches!(result, ShouldInterceptResult::Forward);
        assert!(state.pending_release_binds.contains_key(&CLOSE_KEY_CODE));

        let result = release_close_key(&mut state, &bindings, Modifiers::SUPER);
        assert_matches!(
            result,
            ShouldInterceptResult::ForwardAndHandle(Bind {
                action: BoundAction::Release(Action::CloseWindow),
                ..
            })
        );
        assert!(state.pending_release_binds.is_empty());
    }

    #[test]
    fn release_only_bind_not_allowed_while_locked_is_not_recorded_while_locked() {
        let bindings = Binds(vec![close_bind(BoundAction::Release(Action::CloseWindow))]);

        let mut state = TestState {
            is_locked: true,
            ..create_test_state()
        };
        let result = press_close_key(&mut state, &bindings, Modifiers::SUPER);
        assert_matches!(result, ShouldInterceptResult::Forward);
        assert!(state.pending_release_binds.is_empty());

        let result = release_close_key(&mut state, &bindings, Modifiers::SUPER);
        assert_matches!(result, ShouldInterceptResult::Forward);
        assert!(state.pending_release_binds.is_empty());
    }

    #[test]
    fn bind_allowed_during_screenshot_requires_both_actions_of_a_both_bind() {
        // A press could start something that its release would never undo, so both actions must be
        // allowed while the screenshot UI is open.
        let both = |press, release| close_bind(BoundAction::Both { press, release });
        assert!(!bind_allowed_during_screenshot(
            &both(Action::MoveColumnLeft(true), Action::CloseWindow),
            true
        ));
        assert!(!bind_allowed_during_screenshot(
            &both(Action::CloseWindow, Action::MoveColumnLeft(true)),
            true
        ));
        assert!(bind_allowed_during_screenshot(
            &both(Action::MoveColumnLeft(true), Action::MoveWindowUp(true)),
            true
        ));
    }

    #[test]
    fn bind_allowed_during_screenshot_requires_only_the_single_action() {
        assert!(bind_allowed_during_screenshot(
            &close_bind(BoundAction::Press(Action::MoveColumnLeft(true))),
            true
        ));
        assert!(!bind_allowed_during_screenshot(
            &close_bind(BoundAction::Press(Action::CloseWindow)),
            true
        ));
    }

    #[test]
    fn bind_allowed_during_screenshot_always_allows_a_both_bind_release() {
        // The release only happens if its press ran, so the screenshot UI opening in between must
        // not block it.
        let both = |press, release| close_bind(BoundAction::Both { press, release });
        assert!(bind_allowed_during_screenshot(
            &both(Action::MoveColumnLeft(true), Action::CloseWindow),
            false
        ));
        assert!(bind_allowed_during_screenshot(
            &both(Action::CloseWindow, Action::MoveColumnLeft(true)),
            false
        ));

        // A release-only bind has no press to undo, so its own action must be allowed.
        assert!(bind_allowed_during_screenshot(
            &close_bind(BoundAction::Release(Action::MoveColumnLeft(true))),
            false
        ));
        assert!(!bind_allowed_during_screenshot(
            &close_bind(BoundAction::Release(Action::CloseWindow)),
            false
        ));
    }

    #[test]
    fn confined_pointer_move_stays_strict_when_window_captures() {
        assert!(confined_pointer_move_should_be_prevented(
            Some(true),
            false,
            true,
        ));
        assert!(confined_pointer_move_should_be_prevented(
            Some(true),
            true,
            false,
        ));
        assert!(!confined_pointer_move_should_be_prevented(
            Some(true),
            true,
            true,
        ));
    }

    #[test]
    fn confined_pointer_move_allows_leaving_window_without_capture() {
        assert!(!confined_pointer_move_should_be_prevented(
            Some(false),
            false,
            false,
        ));
    }

    #[test]
    fn confined_pointer_move_keeps_stock_confinement_without_rule() {
        assert!(confined_pointer_move_should_be_prevented(None, false, true));
        assert!(confined_pointer_move_should_be_prevented(None, true, false));
        assert!(!confined_pointer_move_should_be_prevented(None, true, true));
    }

    #[test]
    fn overview_drag_bind_matches_exact_bind() {
        let bindings = vec![Bind {
            key: Key {
                trigger: Trigger::MouseLeft,
                modifiers: Modifiers::COMPOSITOR,
            },
            action: BoundAction::Press(Action::MoveWindowInteractively),
            repeat: true,
            cooldown: None,
            allow_when_locked: false,
            allow_inhibiting: true,
            hotkey_overlay_title: None,
            pass_through: None,
        }];

        assert!(overview_drag_bind_matches(
            &bindings,
            ModKey::Super,
            Trigger::MouseLeft,
            ModifiersState {
                logo: true,
                ..Default::default()
            },
            &Action::MoveWindowInteractively,
        ));
    }

    #[test]
    fn overview_drag_bind_matches_same_button_without_modifiers() {
        let bindings = vec![Bind {
            key: Key {
                trigger: Trigger::MouseLeft,
                modifiers: Modifiers::COMPOSITOR,
            },
            action: BoundAction::Press(Action::MoveWindowInteractively),
            repeat: true,
            cooldown: None,
            allow_when_locked: false,
            allow_inhibiting: true,
            hotkey_overlay_title: None,
            pass_through: None,
        }];

        assert!(overview_drag_bind_matches(
            &bindings,
            ModKey::Super,
            Trigger::MouseLeft,
            ModifiersState::default(),
            &Action::MoveWindowInteractively,
        ));
    }

    #[test]
    fn overview_drag_bind_does_not_match_other_drag_actions() {
        let bindings = vec![Bind {
            key: Key {
                trigger: Trigger::MouseLeft,
                modifiers: Modifiers::COMPOSITOR,
            },
            action: BoundAction::Press(Action::ResizeWindowInteractively),
            repeat: true,
            cooldown: None,
            allow_when_locked: false,
            allow_inhibiting: true,
            hotkey_overlay_title: None,
            pass_through: None,
        }];

        assert!(!overview_drag_bind_matches(
            &bindings,
            ModKey::Super,
            Trigger::MouseLeft,
            ModifiersState::default(),
            &Action::MoveWindowInteractively,
        ));
    }

    #[test]
    fn overview_drag_bind_matches_move_view_on_same_button_without_modifiers() {
        let bindings = vec![Bind {
            key: Key {
                trigger: Trigger::MouseMiddle,
                modifiers: Modifiers::COMPOSITOR,
            },
            action: BoundAction::Press(Action::MoveViewOrSwitchWorkspaceInteractively),
            repeat: true,
            cooldown: None,
            allow_when_locked: false,
            allow_inhibiting: true,
            hotkey_overlay_title: None,
            pass_through: None,
        }];

        assert!(overview_drag_bind_matches(
            &bindings,
            ModKey::Super,
            Trigger::MouseMiddle,
            ModifiersState::default(),
            &Action::MoveViewOrSwitchWorkspaceInteractively,
        ));
    }

    #[test]
    fn mods_with_tablet_binds_collect_known_modifiers() {
        let binds = Binds(vec![
            Bind {
                key: Key {
                    trigger: Trigger::TabletPress,
                    modifiers: Modifiers::COMPOSITOR,
                },
                action: BoundAction::Press(Action::CloseWindow),
                repeat: true,
                cooldown: None,
                allow_when_locked: false,
                allow_inhibiting: true,
                hotkey_overlay_title: None,
                pass_through: None,
            },
            Bind {
                key: Key {
                    trigger: Trigger::TabletButton(332),
                    modifiers: Modifiers::CTRL | Modifiers::ALT,
                },
                action: BoundAction::Press(Action::CloseWindow),
                repeat: true,
                cooldown: None,
                allow_when_locked: false,
                allow_inhibiting: true,
                hotkey_overlay_title: None,
                pass_through: None,
            },
            Bind {
                key: Key {
                    trigger: Trigger::MouseLeft,
                    modifiers: Modifiers::SHIFT,
                },
                action: BoundAction::Press(Action::CloseWindow),
                repeat: true,
                cooldown: None,
                allow_when_locked: false,
                allow_inhibiting: true,
                hotkey_overlay_title: None,
                pass_through: None,
            },
        ]);

        let mods = mods_with_tablet_binds(ModKey::Super, &binds);
        assert!(mods.contains(&Modifiers::SUPER));
        assert!(mods.contains(&(Modifiers::CTRL | Modifiers::ALT)));
        assert!(!mods.contains(&Modifiers::SHIFT));
    }

    #[test]
    fn find_configured_bind_matches_tablet_triggers() {
        let bind = Bind {
            key: Key {
                trigger: Trigger::TabletButton(332),
                modifiers: Modifiers::COMPOSITOR | Modifiers::SHIFT,
            },
            action: BoundAction::Press(Action::CloseWindow),
            repeat: true,
            cooldown: None,
            allow_when_locked: false,
            allow_inhibiting: true,
            hotkey_overlay_title: None,
            pass_through: None,
        };

        assert_eq!(
            find_configured_bind(
                [&bind],
                ModKey::Super,
                Trigger::TabletButton(332),
                ModifiersState {
                    logo: true,
                    shift: true,
                    ..Default::default()
                },
            )
            .as_ref(),
            Some(&bind),
        );
    }

    #[test]
    fn aborting_pointer_grab_clears_active_tablet_drag_state() {
        let mut f = set_up_window();
        let press = TabletToolPress {
            tool: TabletToolDescriptor {
                tool_type: TabletToolType::Pen,
                hardware_serial: 1,
                hardware_id_wacom: 1,
                capabilities: TabletToolCapabilities::empty(),
            },
            button: 0x110,
        };

        let state = f.niri_state();
        state.move_cursor(Point::from((50., 50.)));
        assert!(
            state.try_start_move_window_interactively(press.button, SERIAL_COUNTER.next_serial(),)
        );
        state.niri.suppressed_tablet_presses.insert(press.clone());
        state.niri.active_tablet_grab = Some(press.clone());

        let pointer = state.niri.seat.get_pointer().unwrap();
        assert!(pointer.is_grabbed());
        pointer.unset_grab(
            state,
            SERIAL_COUNTER.next_serial(),
            InputTime::from_millis(1),
        );
        state.abort_active_tablet_drag_action(InputTime::from_millis(1));

        assert!(!pointer.is_grabbed());
        assert!(state.niri.active_tablet_grab.is_none());
        assert!(!state.niri.suppressed_tablet_presses.contains(&press));
    }
}
