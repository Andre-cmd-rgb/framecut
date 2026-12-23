//! Keeps tooltips off the video. The video is a native window above everything the UI draws, so
//! a tooltip that opens over it (the viewer's own buttons sit right above it) would be cut off
//! or not seen at all.

use gpui::{
    AnyElement, App, Bounds, Element, ElementId, Global, GlobalElementId, InspectorElementId,
    IntoElement, LayoutId, Pixels, Point, Size, Window, point, px,
};

/// Where the video covers the window now, if anywhere.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct VideoArea(Option<Bounds<Pixels>>);

impl Global for VideoArea {}

impl VideoArea {
    pub fn set(area: Option<Bounds<Pixels>>, cx: &mut App) {
        let now = VideoArea(area);
        if cx.try_global::<VideoArea>() != Some(&now) {
            cx.set_global(now);
        }
    }
}

/// Room between a moved tooltip and the video.
const GAP: Pixels = px(4.);

/// Where a tooltip that would open at `tip` goes: beside `video` inside the window, as near as
/// it gets, or where it was when it isn't over the video or fits nowhere. It opens one pixel off
/// the pointer, down and to a side, and moves along one axis only, so it never gets under it.
fn beside(tip: Bounds<Pixels>, video: Bounds<Pixels>, window: Size<Pixels>) -> Point<Pixels> {
    if !tip.intersects(&video) {
        return tip.origin;
    }
    let (at, size) = (tip.origin, tip.size);
    let up = point(at.x, video.top() - GAP - size.height);
    let down = point(at.x, video.bottom() + GAP);
    let left = point(video.left() - GAP - size.width, at.y);
    let right = point(video.right() + GAP, at.y);
    let fits = |p: &Point<Pixels>| {
        p.x >= px(0.)
            && p.y >= px(0.)
            && p.x + size.width <= window.width
            && p.y + size.height <= window.height
    };
    // How far it moves, and how much of that leaves it apart from where it would open, next to
    // the pointer: that counts first.
    let far = |p: &Point<Pixels>| {
        let (x, y) = ((p.x - at.x).abs(), (p.y - at.y).abs());
        let apart = (x - size.width).max(y - size.height).max(px(0.));
        (f32::from(apart), f32::from(x + y))
    };
    let nearer = |a: &Point<Pixels>, b: &Point<Pixels>| {
        let (a, b) = (far(a), far(b));
        a.0.total_cmp(&b.0).then(a.1.total_cmp(&b.1))
    };
    [up, down, left, right]
        .into_iter()
        .filter(fits)
        .min_by(nearer)
        .unwrap_or(at)
}

/// Draws `child` beside the video when it would open over it.
pub struct BesideVideo(AnyElement);

impl BesideVideo {
    pub fn new(child: impl IntoElement) -> BesideVideo {
        BesideVideo(child.into_any_element())
    }
}

impl Element for BesideVideo {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        (self.0.request_layout(window, cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        let to = match cx.try_global::<VideoArea>() {
            Some(VideoArea(Some(video))) => beside(bounds, *video, window.viewport_size()),
            _ => bounds.origin,
        };
        window.with_element_offset(to - bounds.origin, |window| self.0.prepaint(window, cx));
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        self.0.paint(window, cx);
    }
}

#[cfg(test)]
mod tests {
    use gpui::size;

    use super::*;

    fn area(x: f32, y: f32, w: f32, h: f32) -> Bounds<Pixels> {
        Bounds::new(point(px(x), px(y)), size(px(w), px(h)))
    }

    #[test]
    fn a_tooltip_over_the_video_moves_beside_it() {
        let window = size(px(1440.), px(900.));
        let video = area(320., 72., 800., 450.);
        let at = |tip| beside(tip, video, window);
        // Beside the video: where it opens.
        assert_eq!(at(area(100., 300., 200., 26.)), point(px(100.), px(300.)));
        // A button of the viewer's header, right above the picture: above the picture, still
        // right of the pointer. A long one too.
        assert_eq!(at(area(900., 60., 220., 26.)), point(px(900.), px(42.)));
        assert_eq!(at(area(690., 60., 420., 60.)), point(px(690.), px(8.)));
        // A clip in the browser on its left.
        assert_eq!(at(area(281., 300., 300., 26.)), point(px(16.), px(300.)));
        // The transport below, near the window's end, whose tooltips open upwards.
        let low = size(px(1440.), px(560.));
        assert_eq!(
            beside(area(700., 510., 200., 26.), video, low),
            point(px(700.), px(526.))
        );
    }

    #[test]
    fn a_tooltip_that_fits_nowhere_beside_the_video_stays() {
        let window = size(px(800.), px(500.));
        let video = area(10., 10., 780., 480.);
        let tip = area(300., 200., 200., 26.);
        assert_eq!(beside(tip, video, window), tip.origin);
    }
}
