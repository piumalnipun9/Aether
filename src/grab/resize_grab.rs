// SPDX-License-Identifier: GPL-3.0-or-later

use smithay::{
    desktop::WindowSurface,
    input::{
        Seat, SeatHandler,
        pointer::{
            AxisFrame, ButtonEvent, CursorIcon, CursorImageStatus, Focus, GestureHoldBeginEvent,
            GestureHoldEndEvent, GesturePinchBeginEvent, GesturePinchEndEvent,
            GesturePinchUpdateEvent, GestureSwipeBeginEvent, GestureSwipeEndEvent,
            GestureSwipeUpdateEvent, GrabStartData, PointerGrab, PointerInnerHandle,
        },
    },
    reexports::{
        wayland_protocols::xdg::shell::server::xdg_toplevel,
        wayland_server::protocol::wl_surface::WlSurface,
    },
    utils::{IsAlive, Logical, Point, Rectangle, Size},
    wayland::{compositor, shell::xdg::SurfaceCachedState},
    xwayland,
};
use tracing::warn;

use crate::{
    focus::pointer::PointerFocusTarget,
    layout::tree::ResizeDir,
    state::{Pinnacle, State, WithState},
    util::transaction::{Location, TransactionBuilder},
    window::{WindowElement, window_state::LayoutModeKind},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResizeEdge(pub xdg_toplevel::ResizeEdge);

impl From<xwayland::xwm::ResizeEdge> for ResizeEdge {
    fn from(value: xwayland::xwm::ResizeEdge) -> Self {
        match value {
            xwayland::xwm::ResizeEdge::Bottom => Self(xdg_toplevel::ResizeEdge::Bottom),
            xwayland::xwm::ResizeEdge::BottomLeft => Self(xdg_toplevel::ResizeEdge::BottomLeft),
            xwayland::xwm::ResizeEdge::BottomRight => Self(xdg_toplevel::ResizeEdge::BottomRight),
            xwayland::xwm::ResizeEdge::Left => Self(xdg_toplevel::ResizeEdge::Left),
            xwayland::xwm::ResizeEdge::Right => Self(xdg_toplevel::ResizeEdge::Right),
            xwayland::xwm::ResizeEdge::Top => Self(xdg_toplevel::ResizeEdge::Top),
            xwayland::xwm::ResizeEdge::TopLeft => Self(xdg_toplevel::ResizeEdge::TopLeft),
            xwayland::xwm::ResizeEdge::TopRight => Self(xdg_toplevel::ResizeEdge::TopRight),
        }
    }
}

impl From<xdg_toplevel::ResizeEdge> for ResizeEdge {
    fn from(value: xdg_toplevel::ResizeEdge) -> Self {
        Self(value)
    }
}

impl ResizeEdge {
    pub fn cursor_icon(&self) -> CursorIcon {
        match self.0 {
            xdg_toplevel::ResizeEdge::None => CursorIcon::Default, // TODO: possibly different icon here?
            xdg_toplevel::ResizeEdge::Top => CursorIcon::NResize,
            xdg_toplevel::ResizeEdge::Bottom => CursorIcon::SResize,
            xdg_toplevel::ResizeEdge::Left => CursorIcon::WResize,
            xdg_toplevel::ResizeEdge::TopLeft => CursorIcon::NwResize,
            xdg_toplevel::ResizeEdge::BottomLeft => CursorIcon::SwResize,
            xdg_toplevel::ResizeEdge::Right => CursorIcon::EResize,
            xdg_toplevel::ResizeEdge::TopRight => CursorIcon::NeResize,
            xdg_toplevel::ResizeEdge::BottomRight => CursorIcon::SeResize,
            _ => CursorIcon::Default,
        }
    }
}

/// How far outside of a window its edges can be grabbed, which is the gap between tiled ones.
const EDGE_OUTSIDE: f64 = 8.0;
/// How far inside of a window its edges can be grabbed. Any more would be in the way of
/// scroll bars.
const EDGE_INSIDE: f64 = 3.0;
/// How far from a corner an edge resizes both ways.
const CORNER: f64 = 18.0;
/// How far a tiled window's edge is from the end of the usable area at most when there's
/// no window on the other side of it.
const OUTER_GAP: i32 = 12;

/// Which sides of a window can be resized by dragging them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Sides {
    left: bool,
    right: bool,
    top: bool,
    bottom: bool,
}

/// What `point` is on of a window at `geo`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Hit {
    /// Nothing, so what's below the window is there.
    Outside,
    /// The window itself, or an edge that can't be dragged.
    Window,
    Edge(xdg_toplevel::ResizeEdge),
}

fn hit(geo: Rectangle<f64, Logical>, point: Point<f64, Logical>, sides: Sides) -> Hit {
    use xdg_toplevel::ResizeEdge as Edge;

    // How far the point is into the window from each side.
    let left = point.x - geo.loc.x;
    let right = geo.loc.x + geo.size.w - point.x;
    let top = point.y - geo.loc.y;
    let bottom = geo.loc.y + geo.size.h - point.y;

    let nearest = left.min(right).min(top).min(bottom);
    if nearest < -EDGE_OUTSIDE {
        return Hit::Outside;
    }
    if nearest >= EDGE_INSIDE {
        return Hit::Window;
    }

    // Near a corner, the other side counts from further away. Small windows are all
    // corners, where the closer side wins.
    let is_left = sides.left && left < CORNER && left <= right;
    let is_right = sides.right && right < CORNER && !is_left;
    let is_top = sides.top && top < CORNER && top <= bottom;
    let is_bottom = sides.bottom && bottom < CORNER && !is_top;

    // One of the sides has to actually be there, and not just be close to the corner.
    let on_side = (is_left && left < EDGE_INSIDE)
        || (is_right && right < EDGE_INSIDE)
        || (is_top && top < EDGE_INSIDE)
        || (is_bottom && bottom < EDGE_INSIDE);

    let edge = match (is_left, is_right, is_top, is_bottom) {
        _ if !on_side => Edge::None,
        (true, _, true, _) => Edge::TopLeft,
        (true, _, _, true) => Edge::BottomLeft,
        (_, true, true, _) => Edge::TopRight,
        (_, true, _, true) => Edge::BottomRight,
        (true, ..) => Edge::Left,
        (_, true, ..) => Edge::Right,
        (_, _, true, _) => Edge::Top,
        (.., true) => Edge::Bottom,
        _ => Edge::None,
    };

    if edge != Edge::None {
        Hit::Edge(edge)
    } else if nearest >= 0.0 {
        Hit::Window
    } else {
        Hit::Outside
    }
}

impl Pinnacle {
    /// The window edge at `point` that can be dragged, with where its window is.
    ///
    /// `windows` go from top to bottom.
    pub fn window_edge_under(
        &self,
        point: Point<f64, Logical>,
        windows: &[&WindowElement],
    ) -> Option<(PointerFocusTarget, Point<f64, Logical>)> {
        for window in windows {
            let Some(geo) = self.space.element_geometry(window) else {
                continue;
            };

            let sides = self.resizable_sides(window, geo);
            match hit(geo.to_f64(), point, sides) {
                Hit::Outside => (),
                Hit::Window => return None,
                Hit::Edge(edge) => {
                    return Some((
                        PointerFocusTarget::Edge((*window).clone(), edge.into()),
                        geo.loc.to_f64(),
                    ));
                }
            }
        }

        None
    }

    fn resizable_sides(&self, window: &WindowElement, geo: Rectangle<i32, Logical>) -> Sides {
        let all = |on| Sides {
            left: on,
            right: on,
            top: on,
            bottom: on,
        };

        if window.is_x11_override_redirect() {
            return all(false);
        }

        match window.with_state(|state| state.layout_mode.current()) {
            LayoutModeKind::Floating | LayoutModeKind::Spilled => {
                let (min_size, max_size) = size_limits(window);
                let fixed = |min: i32, max: i32| min > 0 && min == max;
                let horizontal = !fixed(min_size.w, max_size.w);
                let vertical = !fixed(min_size.h, max_size.h);
                Sides {
                    left: horizontal,
                    right: horizontal,
                    top: vertical,
                    bottom: vertical,
                }
            }
            LayoutModeKind::Tiled => {
                // Tiles only give space to each other, so the outer sides can't move.
                let Some(output) = window.output(self) else {
                    return all(false);
                };
                let mut zone = crate::shell::usable_zone(&output);
                zone.loc += output.current_location();
                let end = geo.loc + geo.size;
                let zone_end = zone.loc + zone.size;
                Sides {
                    left: geo.loc.x - zone.loc.x > OUTER_GAP,
                    right: zone_end.x - end.x > OUTER_GAP,
                    top: geo.loc.y - zone.loc.y > OUTER_GAP,
                    bottom: zone_end.y - end.y > OUTER_GAP,
                }
            }
            LayoutModeKind::Maximized | LayoutModeKind::Fullscreen => all(false),
        }
    }
}

/// The smallest and largest sizes `window` asks to have. Zero means there's no limit.
fn size_limits(window: &WindowElement) -> (Size<i32, Logical>, Size<i32, Logical>) {
    match window.underlying_surface() {
        WindowSurface::Wayland(toplevel) => {
            compositor::with_states(toplevel.wl_surface(), |states| {
                let mut guard = states.cached_state.get::<SurfaceCachedState>();
                let data = guard.current();
                (data.min_size, data.max_size)
            })
        }
        WindowSurface::X11(surface) => (
            surface.min_size().unwrap_or_default(),
            surface.max_size().unwrap_or_default(),
        ),
    }
}

pub struct ResizeSurfaceGrab {
    start_data: GrabStartData<State>,
    window: WindowElement,
    edges: ResizeEdge,
    initial_window_geo: Rectangle<i32, Logical>,
    last_window_size: Size<i32, Logical>,
    /// Where the pointer went while the last resize was still going on.
    pending_location: Option<Point<f64, Logical>>,
    button_used: u32,
}

impl ResizeSurfaceGrab {
    pub fn start(
        start_data: GrabStartData<State>,
        window: WindowElement,
        edges: ResizeEdge,
        initial_window_geo: Rectangle<i32, Logical>,
        button_used: u32,
    ) -> Option<Self> {
        Some(Self {
            start_data,
            window,
            edges,
            initial_window_geo,
            last_window_size: initial_window_geo.size,
            pending_location: None,
            button_used,
        })
    }

    /// Resizes the window for the pointer being at `location`.
    fn resize_to(&mut self, state: &mut State, location: Point<f64, Logical>) {
        let Some(output) = self.window.output(&state.pinnacle) else {
            return;
        };

        state.pinnacle.layout_state.pending_resize = true;

        let delta = (location - self.start_data.location).to_i32_round::<i32>();

        let mut new_window_width = self.initial_window_geo.size.w;
        let mut new_window_height = self.initial_window_geo.size.h;

        if let xdg_toplevel::ResizeEdge::Left
        | xdg_toplevel::ResizeEdge::TopLeft
        | xdg_toplevel::ResizeEdge::BottomLeft = self.edges.0
        {
            new_window_width = self.initial_window_geo.size.w - delta.x;
        }
        if let xdg_toplevel::ResizeEdge::Right
        | xdg_toplevel::ResizeEdge::TopRight
        | xdg_toplevel::ResizeEdge::BottomRight = self.edges.0
        {
            new_window_width = self.initial_window_geo.size.w + delta.x;
        }
        if let xdg_toplevel::ResizeEdge::Top
        | xdg_toplevel::ResizeEdge::TopRight
        | xdg_toplevel::ResizeEdge::TopLeft = self.edges.0
        {
            new_window_height = self.initial_window_geo.size.h - delta.y;
        }
        if let xdg_toplevel::ResizeEdge::Bottom
        | xdg_toplevel::ResizeEdge::BottomRight
        | xdg_toplevel::ResizeEdge::BottomLeft = self.edges.0
        {
            new_window_height = self.initial_window_geo.size.h + delta.y;
        }

        let (min_size, max_size) = size_limits(&self.window);

        let min_width = i32::max(1, min_size.w);
        let min_height = i32::max(1, min_size.h);

        let max_width = if max_size.w != 0 { max_size.w } else { i32::MAX };
        let max_height = if max_size.h != 0 { max_size.h } else { i32::MAX };

        self.last_window_size = Size::from((
            new_window_width.clamp(min_width, max_width),
            new_window_height.clamp(min_height, max_height),
        ));

        if self.window.with_state(|state| state.layout_mode.is_tiled()) {
            let (resize_x_dir, resize_y_dir) = match self.edges.0 {
                xdg_toplevel::ResizeEdge::Top => (ResizeDir::Ahead, ResizeDir::Behind),
                xdg_toplevel::ResizeEdge::Bottom => (ResizeDir::Ahead, ResizeDir::Ahead),
                xdg_toplevel::ResizeEdge::Left => (ResizeDir::Behind, ResizeDir::Ahead),
                xdg_toplevel::ResizeEdge::TopLeft => (ResizeDir::Behind, ResizeDir::Behind),
                xdg_toplevel::ResizeEdge::BottomLeft => (ResizeDir::Behind, ResizeDir::Ahead),
                xdg_toplevel::ResizeEdge::Right => (ResizeDir::Ahead, ResizeDir::Ahead),
                xdg_toplevel::ResizeEdge::TopRight => (ResizeDir::Ahead, ResizeDir::Behind),
                xdg_toplevel::ResizeEdge::BottomRight => (ResizeDir::Ahead, ResizeDir::Ahead),
                _ => (ResizeDir::Ahead, ResizeDir::Ahead),
            };

            state.resize_tile(
                &self.window,
                (new_window_width.max(1), new_window_height.max(1)).into(),
                resize_x_dir,
                resize_y_dir,
            );

            return;
        }

        self.window
            .with_state_mut(|state| state.floating_size = self.last_window_size);

        self.window.set_pending_geo(
            self.last_window_size,
            Some(self.initial_window_geo.loc + delta),
        );

        let serial = self
            .window
            .toplevel()
            .and_then(|tl| tl.send_pending_configure());

        let mut transaction_builder = TransactionBuilder::new();
        transaction_builder.add(
            &self.window,
            Location::FloatingResize {
                edges: self.edges,
                initial_geo: self.initial_window_geo,
            },
            serial,
            &state.pinnacle.loop_handle,
        );
        state
            .pinnacle
            .layout_state
            .pending_transactions
            .add_for_output(
                &output,
                transaction_builder.into_pending(Vec::new(), false, true),
            );
    }

    fn ungrab(&mut self) {
        if !self.window.alive() {
            return;
        }

        if let Some(toplevel) = self.window.toplevel() {
            toplevel.with_pending_state(|state| {
                state.states.unset(xdg_toplevel::State::Resizing);
            });

            toplevel.send_pending_configure();
        }
    }
}

impl PointerGrab<State> for ResizeSurfaceGrab {
    fn frame(&mut self, data: &mut State, handle: &mut PointerInnerHandle<'_, State>) {
        handle.frame(data);
    }

    fn motion(
        &mut self,
        state: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        _focus: Option<(<State as SeatHandler>::PointerFocus, Point<f64, Logical>)>,
        event: &smithay::input::pointer::MotionEvent,
    ) {
        handle.motion(state, None, event);

        let output = self.window.output(&state.pinnacle);

        if !self.window.alive() || output.is_none() {
            state
                .pinnacle
                .cursor_state
                .set_cursor_image(CursorImageStatus::default_named());
            handle.unset_grab(self, state, event.serial, event.time, true);
            return;
        }

        if state.pinnacle.layout_state.pending_resize {
            self.pending_location = Some(event.location);
            return;
        }

        self.pending_location = None;
        self.resize_to(state, event.location);
    }

    fn relative_motion(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        focus: Option<(<State as SeatHandler>::PointerFocus, Point<f64, Logical>)>,
        event: &smithay::input::pointer::RelativeMotionEvent,
    ) {
        handle.relative_motion(data, focus, event);
    }

    fn button(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &ButtonEvent,
    ) {
        handle.button(data, event);

        if !handle.current_pressed().contains(&self.button_used) {
            // End up where the button was let go and not where the window had caught up to.
            if let Some(location) = self.pending_location.take()
                && self.window.alive()
            {
                self.resize_to(data, location);
            }
            data.pinnacle
                .cursor_state
                .set_cursor_image(CursorImageStatus::default_named());
            handle.unset_grab(self, data, event.serial, event.time, true);
        }
    }

    fn axis(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        details: AxisFrame,
    ) {
        handle.axis(data, details);
    }

    fn start_data(&self) -> &GrabStartData<State> {
        &self.start_data
    }

    fn unset(&mut self, _data: &mut State) {
        self.ungrab();
    }

    fn gesture_swipe_begin(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GestureSwipeBeginEvent,
    ) {
        handle.gesture_swipe_begin(data, event);
    }

    fn gesture_swipe_update(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GestureSwipeUpdateEvent,
    ) {
        handle.gesture_swipe_update(data, event);
    }

    fn gesture_swipe_end(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GestureSwipeEndEvent,
    ) {
        handle.gesture_swipe_end(data, event);
    }

    fn gesture_pinch_begin(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GesturePinchBeginEvent,
    ) {
        handle.gesture_pinch_begin(data, event);
    }

    fn gesture_pinch_update(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GesturePinchUpdateEvent,
    ) {
        handle.gesture_pinch_update(data, event);
    }

    fn gesture_pinch_end(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GesturePinchEndEvent,
    ) {
        handle.gesture_pinch_end(data, event);
    }

    fn gesture_hold_begin(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GestureHoldBeginEvent,
    ) {
        handle.gesture_hold_begin(data, event);
    }

    fn gesture_hold_end(
        &mut self,
        data: &mut State,
        handle: &mut PointerInnerHandle<'_, State>,
        event: &GestureHoldEndEvent,
    ) {
        handle.gesture_hold_end(data, event);
    }
}

impl State {
    /// The application requests a resize e.g. when you drag the edges of a window.
    pub fn resize_request_client(
        &mut self,
        surface: &WlSurface,
        seat: &Seat<State>,
        serial: smithay::utils::Serial,
        edges: self::ResizeEdge,
        button_used: u32,
    ) {
        let pointer = seat.get_pointer().expect("seat had no pointer");

        if let Some(start_data) = crate::grab::pointer_grab_start_data(&pointer, surface, serial) {
            let Some(window) = self.pinnacle.window_for_surface(surface).cloned() else {
                tracing::error!("Surface had no window, cancelling resize request");
                return;
            };

            if window.with_state(|state| {
                state.layout_mode.is_maximized() || state.layout_mode.is_fullscreen()
            }) {
                return;
            }

            let Some(initial_window_geo) = self.pinnacle.space.element_geometry(&window) else {
                return;
            };

            if let Some(window) = self.pinnacle.window_for_surface(surface)
                && let Some(toplevel) = window.toplevel()
            {
                toplevel.with_pending_state(|state| {
                    state.states.set(xdg_toplevel::State::Resizing);
                });

                toplevel.send_pending_configure();
            }

            // A resize that never finished shouldn't be in the way of this one.
            self.pinnacle.layout_state.pending_resize = false;

            let grab = ResizeSurfaceGrab::start(
                start_data,
                window,
                edges,
                initial_window_geo,
                button_used,
            );

            if let Some(grab) = grab {
                pointer.set_grab(self, grab, serial, Focus::Clear);
            }
        }
    }

    /// The compositor requested a resize e.g. you hold the mod key and right-click drag.
    pub fn resize_request_server(
        &mut self,
        surface: &WlSurface,
        seat: &Seat<State>,
        serial: smithay::utils::Serial,
        edges: self::ResizeEdge,
        button_used: u32,
    ) {
        let pointer = seat.get_pointer().expect("seat had no pointer");

        let Some(window) = self.pinnacle.window_for_surface(surface).cloned() else {
            tracing::error!("Surface had no window, cancelling resize request");
            return;
        };

        if window.with_state(|state| {
            state.layout_mode.is_maximized() || state.layout_mode.is_fullscreen()
        }) {
            return;
        }

        let Some(initial_window_geo) = self.pinnacle.space.element_geometry(&window) else {
            warn!("Resize request on unmapped surface");
            return;
        };

        if let Some(window) = self.pinnacle.window_for_surface(surface)
            && let Some(toplevel) = window.toplevel()
        {
            toplevel.with_pending_state(|state| {
                state.states.set(xdg_toplevel::State::Resizing);
            });

            toplevel.send_pending_configure();
        }

        let start_data = smithay::input::pointer::GrabStartData {
            focus: None,
            button: button_used,
            location: pointer.current_location(),
        };

        self.pinnacle.layout_state.pending_resize = false;

        let grab =
            ResizeSurfaceGrab::start(start_data, window, edges, initial_window_geo, button_used);

        if let Some(grab) = grab {
            pointer.set_grab(self, grab, serial, Focus::Clear);

            self.pinnacle
                .cursor_state
                .set_cursor_image(CursorImageStatus::Named(edges.cursor_icon()));
        }
    }
}

#[cfg(test)]
mod tests {
    use xdg_toplevel::ResizeEdge as Edge;

    use super::*;

    const ALL: Sides = Sides {
        left: true,
        right: true,
        top: true,
        bottom: true,
    };

    fn at(x: f64, y: f64, sides: Sides) -> Hit {
        let geo = Rectangle::new((100.0, 100.0).into(), (400.0, 300.0).into());
        hit(geo, (x, y).into(), sides)
    }

    #[test]
    fn edges_reach_into_the_gap() {
        assert_eq!(at(95.0, 250.0, ALL), Hit::Edge(Edge::Left));
        assert_eq!(at(101.0, 250.0, ALL), Hit::Edge(Edge::Left));
        assert_eq!(at(505.0, 250.0, ALL), Hit::Edge(Edge::Right));
        assert_eq!(at(300.0, 95.0, ALL), Hit::Edge(Edge::Top));
        assert_eq!(at(300.0, 405.0, ALL), Hit::Edge(Edge::Bottom));
        assert_eq!(at(110.0, 250.0, ALL), Hit::Window);
        assert_eq!(at(90.0, 250.0, ALL), Hit::Outside);
    }

    #[test]
    fn corners_resize_both_ways() {
        assert_eq!(at(95.0, 95.0, ALL), Hit::Edge(Edge::TopLeft));
        assert_eq!(at(95.0, 110.0, ALL), Hit::Edge(Edge::TopLeft));
        assert_eq!(at(490.0, 402.0, ALL), Hit::Edge(Edge::BottomRight));
        // This is close to the corner, but well inside of the window.
        assert_eq!(at(110.0, 110.0, ALL), Hit::Window);
    }

    #[test]
    fn sides_that_cannot_move_are_not_edges() {
        let right = Sides {
            left: false,
            top: false,
            bottom: false,
            ..ALL
        };
        assert_eq!(at(95.0, 250.0, right), Hit::Outside);
        assert_eq!(at(101.0, 250.0, right), Hit::Window);
        assert_eq!(at(505.0, 102.0, right), Hit::Edge(Edge::Right));
        // On the top side, close to the right one.
        assert_eq!(at(490.0, 95.0, right), Hit::Outside);
    }
}
