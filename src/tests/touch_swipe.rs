use niri_config::{Action, Config};
use smithay::backend::input::{InputEvent, InputTime};
use smithay::utils::Point;
use wayland_client::protocol::wl_surface::WlSurface;

use super::client::ClientId;
use super::test_input_backend::{TestInputBackend, TestTouchEvent};
use super::*;
use crate::utils::get_monotonic_time;

struct Touchscreen {
    f: Fixture,
    id: ClientId,
    time: u64,
    points: Vec<(u32, (f64, f64))>,
}

impl Touchscreen {
    /// Three windows, 600 px wide each, from left to right. The last one is focused.
    fn new(config: &str) -> Self {
        let config = Config::parse_mem(config).unwrap();
        let mut f = Fixture::with_config(config);
        f.add_output(1, (1920, 1080));
        f.niri_state().niri.seat.add_touch();

        let id = f.add_client();
        for _ in 0..3 {
            open_window(&mut f, id);
        }
        f.niri_complete_animations();
        f.double_roundtrip(id);

        let mut rv = Self {
            f,
            id,
            time: 0,
            points: Vec::new(),
        };
        rv.events();
        rv
    }

    fn event(&mut self, slot: u32, location: (f64, f64)) -> TestTouchEvent {
        TestTouchEvent {
            time: InputTime::from_micros(self.time),
            slot,
            location: Point::from(location),
        }
    }

    fn frame(&mut self) {
        let event = self.event(0, (0., 0.));
        let event = InputEvent::<TestInputBackend>::TouchFrame { event };
        self.f.niri_state().process_input_event(event);
        self.f.double_roundtrip(self.id);
        self.time += 8000;
    }

    fn down(&mut self, slot: u32, x: f64, y: f64) {
        self.points.push((slot, (x, y)));
        let event = self.event(slot, (x, y));
        let event = InputEvent::<TestInputBackend>::TouchDown { event };
        self.f.niri_state().process_input_event(event);
        self.frame();
    }

    fn up(&mut self, slot: u32) {
        self.points.retain(|(s, _)| *s != slot);
        let event = self.event(slot, (0., 0.));
        let event = InputEvent::<TestInputBackend>::TouchUp { event };
        self.f.niri_state().process_input_event(event);
        self.frame();
    }

    /// Moves all fingers that are down in small steps.
    fn swipe(&mut self, dx: f64, dy: f64) {
        for _ in 0..10 {
            for i in 0..self.points.len() {
                let (slot, point) = &mut self.points[i];
                point.0 += dx / 10.;
                point.1 += dy / 10.;
                let (slot, point) = (*slot, *point);
                let event = self.event(slot, point);
                let event = InputEvent::<TestInputBackend>::TouchMotion { event };
                self.f.niri_state().process_input_event(event);
            }
            self.frame();
        }
    }

    fn lift_all(&mut self) {
        for (slot, _) in self.points.clone() {
            self.up(slot);
        }
        self.f.niri_complete_animations();
        self.f.double_roundtrip(self.id);
    }

    fn events(&mut self) -> String {
        self.f.client(self.id).state.take_touch_events()
    }

    /// Index of the focused window in the order of opening.
    fn focused(&mut self) -> usize {
        let layout = &self.f.niri().layout;
        let focus = layout.focus().unwrap().id();
        let mut ids: Vec<_> = layout.windows().map(|(_, win)| win.id()).collect();
        ids.sort_by_key(|id| id.get());
        ids.iter().position(|id| *id == focus).unwrap()
    }

    fn view_pos(&mut self) -> f64 {
        let ws = self.f.niri().layout.active_workspace().unwrap();
        ws.scrolling().view_pos()
    }

    fn workspace(&mut self) -> usize {
        let mon = self.f.niri().layout.active_monitor_ref().unwrap();
        mon.active_workspace_idx()
    }

    fn overview(&mut self) -> bool {
        self.f.niri().layout.is_overview_open()
    }
}

fn open_window(f: &mut Fixture, id: ClientId) -> WlSurface {
    let window = f.client(id).create_window();
    let surface = window.surface.clone();
    window.commit();
    f.roundtrip(id);

    let window = f.client(id).window(&surface);
    window.attach_new_buffer();
    window.set_size(600, 1000);
    window.ack_last_and_commit();
    f.double_roundtrip(id);
    surface
}

#[test]
fn tap_focuses_on_lift() {
    let mut t = Touchscreen::new("");
    assert_eq!(t.focused(), 2);

    t.down(0, 700., 500.);
    // The client gets the touch right away.
    assert_eq!(t.events(), "down 0");
    assert_eq!(t.focused(), 2);

    t.up(0);
    assert_eq!(t.events(), "up 0");
    assert_eq!(t.focused(), 1);
}

#[test]
fn two_fingers_belong_to_the_client() {
    let mut t = Touchscreen::new("");
    t.down(0, 700., 500.);
    t.down(1, 800., 500.);
    assert_eq!(t.events(), "down 0, down 1");
    t.swipe(0., 10.);
    assert!(t.events().starts_with("motion 0, motion 1"));
    t.lift_all();
    assert_eq!(t.events(), "up 0, up 1");
    assert_eq!(t.focused(), 1);
}

#[test]
fn three_finger_tap_changes_nothing() {
    let mut t = Touchscreen::new("");
    let view_pos = t.view_pos();

    t.down(0, 700., 500.);
    t.down(1, 800., 500.);
    assert_eq!(t.events(), "down 0, down 1");
    t.down(2, 900., 500.);
    let events = t.events();
    assert!(events.ends_with("cancel"), "{events}");
    assert!(
        !events.contains("down") && !events.contains("up"),
        "{events}"
    );

    t.swipe(3., 3.);
    t.lift_all();
    assert_eq!(t.events(), "");
    assert_eq!(t.focused(), 2);
    assert_eq!(t.view_pos(), view_pos);
    assert_eq!(t.workspace(), 0);
    assert!(!t.overview());

    // The next touch is a normal one.
    t.down(0, 700., 500.);
    t.up(0);
    assert_eq!(t.events(), "down 0, up 0");
    assert_eq!(t.focused(), 1);
}

#[test]
fn three_fingers_sideways_scroll_the_view() {
    let mut t = Touchscreen::new("");
    let start = t.view_pos();
    for slot in 0..3 {
        t.down(slot, 700. + 100. * f64::from(slot), 500.);
    }
    t.events();

    // The view follows the fingers one to one.
    t.swipe(150., 10.);
    assert!((t.view_pos() - (start - 150.)).abs() < 0.01);

    // After the first finger is up the rest do nothing.
    t.up(0);
    t.f.niri_complete_animations();
    let end = t.view_pos();
    t.swipe(300., 0.);
    assert_eq!(t.view_pos(), end);
    t.lift_all();
    assert_eq!(t.events(), "");
    assert_eq!(t.workspace(), 0);
}

#[test]
fn three_fingers_up_switch_workspace() {
    let mut t = Touchscreen::new("");
    for slot in 0..3 {
        t.down(slot, 700. + 100. * f64::from(slot), 900.);
    }
    t.events();
    t.swipe(10., -700.);
    t.lift_all();
    assert_eq!(t.events(), "");
    assert_eq!(t.workspace(), 1);
}

#[test]
fn four_fingers_up_open_the_overview() {
    let mut t = Touchscreen::new("");
    for slot in 0..4 {
        t.down(slot, 700. + 100. * f64::from(slot), 900.);
    }
    t.swipe(0., -250.);
    t.lift_all();
    assert!(t.overview());
    assert_eq!(t.focused(), 2);

    for slot in 0..4 {
        t.down(slot, 700. + 100. * f64::from(slot), 500.);
    }
    t.swipe(0., 250.);
    t.lift_all();
    assert!(!t.overview());
    assert_eq!(t.focused(), 2);
}

#[test]
fn late_fourth_finger_still_opens_the_overview() {
    for (dx, dy) in [(0., -60.), (60., 0.)] {
        let mut t = Touchscreen::new("");
        let view_pos = t.view_pos();
        for slot in 0..3 {
            t.down(slot, 700. + 100. * f64::from(slot), 900.);
        }
        t.swipe(dx, dy);
        t.down(3, 1000., 900.);
        t.swipe(0., -250.);
        t.lift_all();
        assert!(t.overview());
        assert_eq!(t.workspace(), 0);
        assert_eq!(t.view_pos(), view_pos);
        assert_eq!(t.focused(), 2);
    }
}

#[test]
fn three_finger_tap_in_the_overview_changes_nothing() {
    let mut t = Touchscreen::new("");
    t.f.niri().layout.open_overview();
    t.f.niri_complete_animations();

    // One finger picks the window.
    for slot in 0..3 {
        t.down(slot, 800. + 50. * f64::from(slot), 500.);
    }
    t.lift_all();
    assert!(t.overview());
    assert_eq!(t.focused(), 2);

    t.down(0, 800., 500.);
    t.lift_all();
    assert!(!t.overview());
}

#[test]
fn off_gives_all_fingers_to_the_client() {
    let check = |t: &mut Touchscreen| {
        t.down(0, 700., 500.);
        assert_eq!(t.focused(), 1);
        for slot in 1..4 {
            t.down(slot, 700. + 50. * f64::from(slot), 500.);
        }
        assert_eq!(t.events(), "down 0, down 1, down 2, down 3");
        t.lift_all();
        assert_eq!(t.events(), "up 0, up 1, up 2, up 3");
    };

    let mut t = Touchscreen::new("gestures { touchscreen-swipe { off; }; }");
    check(&mut t);

    let mut t = Touchscreen::new("");
    let state = t.f.niri_state();
    state.do_action(Action::DisableTouchscreenGestures, false, InputTime::now());
    check(&mut t);

    // Back on.
    let state = t.f.niri_state();
    state.do_action(Action::EnableTouchscreenGestures, false, InputTime::now());
    for slot in 0..3 {
        t.down(slot, 700. + 50. * f64::from(slot), 500.);
    }
    assert!(t.events().ends_with("cancel"));
}

#[test]
fn short_flick_is_enough() {
    // The same short swipe, right before now and long ago.
    for (long_ago, workspace) in [(false, 1), (true, 0)] {
        let mut t = Touchscreen::new("");
        if !long_ago {
            // Three fingers down, then ten steps.
            let now = get_monotonic_time().as_micros() as u64;
            t.time = now - 13 * 8000;
        }
        for slot in 0..3 {
            t.down(slot, 700. + 100. * f64::from(slot), 900.);
        }
        t.swipe(0., -200.);
        t.lift_all();
        assert_eq!(t.workspace(), workspace);
    }
}

#[test]
fn short_flick_sideways_is_enough() {
    let mut t = Touchscreen::new("");
    t.f.niri_state()
        .do_action(Action::FullscreenWindow, false, InputTime::now());
    t.f.double_roundtrip(t.id);
    t.f.niri_complete_animations();
    assert_eq!(t.focused(), 2);

    let now = get_monotonic_time().as_micros() as u64;
    t.time = now - 13 * 8000;
    for slot in 0..3 {
        t.down(slot, 700. + 100. * f64::from(slot), 900.);
    }
    t.swipe(250., 0.);
    t.lift_all();
    assert_ne!(t.focused(), 2);
}
