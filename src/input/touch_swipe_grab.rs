use std::collections::HashMap;
use std::time::Duration;

use smithay::backend::input::TouchSlot;
use smithay::input::touch::{
    DownEvent, GrabStartData as TouchGrabStartData, MotionEvent, OrientationEvent, ShapeEvent,
    TouchGrab, TouchInnerHandle, UpEvent,
};
use smithay::input::SeatHandler;
use smithay::output::Output;
use smithay::utils::{Logical, Point};

use crate::niri::State;

/// How many fingers start a touchscreen swipe.
pub const MIN_FINGERS: usize = 3;

/// How far the fingers must move before we decide on a gesture.
///
/// Threshold copied from GNOME Shell, same as for the touchpad swipes.
const RECOGNITION_THRESHOLD: f64 = 16.;

/// A fourth finger that lands after the fingers moved further than this no longer turns the swipe
/// into the overview gesture.
///
/// The fingers never land at exactly the same time, and in a quick swipe the first three can be
/// well past the recognition threshold by the time the fourth one arrives.
const FOURTH_FINGER_THRESHOLD: f64 = 100.;

/// Three- and four-finger swipes on a touchscreen.
///
/// Clients must have their touch points cancelled before this grab starts. Then, it keeps all touch
/// points to itself until the last finger is up.
pub struct TouchSwipeGrab {
    start_data: TouchGrabStartData<State>,
    output: Output,
    gesture: GestureState,

    /// Last known locations of all fingers that are down.
    points: HashMap<TouchSlot, Point<f64, Logical>>,
    /// Mean movement of the fingers since the start of the gesture.
    total: Point<f64, Logical>,

    // Accumulated and applied in frame().
    delta: Point<f64, Logical>,
    event_timestamp: Option<Duration>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GestureState {
    Recognizing,
    ViewOffset,
    WorkspaceSwitch,
    Overview,
    /// The gesture had ended, waiting for the remaining fingers to lift.
    Done,
}

impl TouchSwipeGrab {
    /// Creates the grab.
    ///
    /// `points` are the fingers that are already down. `start_data` describes the one that's about
    /// to go down, it will be added when the grab receives its down event.
    pub fn new(
        start_data: TouchGrabStartData<State>,
        output: Output,
        points: HashMap<TouchSlot, Point<f64, Logical>>,
    ) -> Self {
        Self {
            start_data,
            output,
            gesture: GestureState::Recognizing,
            points,
            total: Point::default(),
            delta: Point::default(),
            event_timestamp: None,
        }
    }

    fn on_fourth_finger(&mut self, data: &mut State, timestamp: Duration) {
        if !matches!(
            self.gesture,
            GestureState::ViewOffset | GestureState::WorkspaceSwitch
        ) {
            return;
        }

        // Account for the movement that's been applied to the layout, but not for the pending one.
        let total = self.total;
        if total.x.hypot(total.y) > FOURTH_FINGER_THRESHOLD {
            return;
        }

        // Bring everything back where it was. This also zeroes out the velocity.
        let layout = &mut data.niri.layout;
        match self.gesture {
            GestureState::ViewOffset => {
                layout.view_offset_gesture_update(total.x, timestamp, false);
            }
            GestureState::WorkspaceSwitch => {
                layout.workspace_switch_gesture_update(total.y, timestamp, false);
            }
            _ => unreachable!(),
        }
        self.end_gesture(data);

        self.gesture = GestureState::Recognizing;
    }

    fn recognize(&mut self, data: &mut State) {
        if self.total.x.hypot(self.total.y) < RECOGNITION_THRESHOLD {
            return;
        }

        let niri = &mut data.niri;
        // The output could've been removed in the meantime.
        if !niri.output_exists(&self.output) {
            self.gesture = GestureState::Done;
            return;
        }

        if self.points.len() > MIN_FINGERS {
            niri.layout.overview_gesture_begin();
            self.gesture = GestureState::Overview;
        } else if self.total.x.abs() > self.total.y.abs() {
            let ws_idx = if niri.layout.is_overview_open() {
                // In the overview, scroll the workspace under the fingers.
                niri.workspace_under(true, self.start_data.location)
                    .map(|(_, ws)| ws.id())
                    .and_then(|id| niri.layout.find_workspace_by_id(id))
                    .map(|(idx, _)| idx)
            } else {
                None
            };

            niri.layout
                .view_offset_gesture_begin(&self.output, ws_idx, false);
            self.gesture = GestureState::ViewOffset;
        } else {
            niri.layout
                .workspace_switch_gesture_begin(&self.output, false);
            self.gesture = GestureState::WorkspaceSwitch;
        }

        // Like in the touchpad gestures, the movement made while recognizing counts.
        self.delta = self.total;
    }

    fn on_frame(&mut self, data: &mut State) {
        let Some(timestamp) = self.event_timestamp.take() else {
            return;
        };

        self.total += self.delta;

        if self.gesture == GestureState::Recognizing {
            self.recognize(data);
        }

        let delta = std::mem::take(&mut self.delta);
        let layout = &mut data.niri.layout;
        let ongoing = match self.gesture {
            GestureState::Recognizing | GestureState::Done => return,
            GestureState::ViewOffset => layout
                .view_offset_gesture_update(-delta.x, timestamp, false)
                .is_some(),
            GestureState::WorkspaceSwitch => layout
                .workspace_switch_gesture_update(-delta.y, timestamp, false)
                .is_some(),
            GestureState::Overview => layout
                .overview_gesture_update(-delta.y, timestamp)
                .is_some(),
        };

        if !ongoing {
            // Something else had ended the gesture, for example the workspace is gone.
            self.gesture = GestureState::Done;
        }

        data.niri.queue_redraw_all();
    }

    fn end_gesture(&mut self, data: &mut State) {
        let layout = &mut data.niri.layout;
        match self.gesture {
            GestureState::Recognizing | GestureState::Done => (),
            GestureState::ViewOffset => {
                layout.view_offset_gesture_end(Some(false));
            }
            GestureState::WorkspaceSwitch => {
                layout.workspace_switch_gesture_end(Some(false));
            }
            GestureState::Overview => {
                layout.overview_gesture_end();
            }
        }

        self.gesture = GestureState::Done;
        data.niri.queue_redraw_all();
    }
}

impl TouchGrab<State> for TouchSwipeGrab {
    fn down(
        &mut self,
        data: &mut State,
        handle: &mut TouchInnerHandle<'_, State>,
        _focus: Option<(<State as SeatHandler>::TouchFocus, Point<f64, Logical>)>,
        event: &DownEvent,
    ) {
        handle.down(data, None, event);

        self.points.insert(event.slot, event.location);

        if self.points.len() == MIN_FINGERS + 1 {
            let timestamp = Duration::from_micros(event.time.micros());
            self.on_fourth_finger(data, timestamp);
        }
    }

    fn up(&mut self, data: &mut State, handle: &mut TouchInnerHandle<'_, State>, event: &UpEvent) {
        handle.up(data, event);

        self.points.remove(&event.slot);

        // The first finger up ends the gesture. The others are about to follow, and their movement
        // while lifting shouldn't count.
        self.on_frame(data);
        self.end_gesture(data);

        if self.points.is_empty() {
            handle.unset_grab(self, data);
        }
    }

    fn motion(
        &mut self,
        data: &mut State,
        handle: &mut TouchInnerHandle<'_, State>,
        _focus: Option<(<State as SeatHandler>::TouchFocus, Point<f64, Logical>)>,
        event: &MotionEvent,
    ) {
        handle.motion(data, None, event);

        let count = self.points.len() as f64;
        let Some(point) = self.points.get_mut(&event.slot) else {
            return;
        };

        // The layout follows the mean of all fingers.
        self.delta += (event.location - *point).downscale(count);
        *point = event.location;
        self.event_timestamp = Some(Duration::from_micros(event.time.micros()));
    }

    fn frame(&mut self, data: &mut State, handle: &mut TouchInnerHandle<'_, State>) {
        handle.frame(data);
        self.on_frame(data);
    }

    fn cancel(&mut self, data: &mut State, handle: &mut TouchInnerHandle<'_, State>) {
        handle.cancel(data);
        handle.unset_grab(self, data);
    }

    fn shape(
        &mut self,
        data: &mut State,
        handle: &mut TouchInnerHandle<'_, State>,
        event: &ShapeEvent,
    ) {
        handle.shape(data, event);
    }

    fn orientation(
        &mut self,
        data: &mut State,
        handle: &mut TouchInnerHandle<'_, State>,
        event: &OrientationEvent,
    ) {
        handle.orientation(data, event);
    }

    fn start_data(&self) -> &TouchGrabStartData<State> {
        &self.start_data
    }

    fn unset(&mut self, data: &mut State) {
        self.end_gesture(data);
    }
}
