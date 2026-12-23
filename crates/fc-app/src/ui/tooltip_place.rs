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

    /// From every place around the picture and in the window's corners, in windows down to the
    /// smallest, tooltips of one line and of three are seen whole and not under the pointer.
    #[test]
    fn tooltips_near_the_edges_of_small_windows_are_seen_whole() {
        let mut moved = 0;
        for (window, video) in [
            (size(px(960.), px(440.)), area(280., 72., 400., 160.)),
            // Without the panels beside it.
            (size(px(960.), px(440.)), area(0., 72., 960., 160.)),
            (size(px(1440.), px(900.)), area(320., 72., 800., 450.)),
            // On the Media page the viewer is at the window's right edge.
            (size(px(1440.), px(900.)), area(780., 72., 660., 700.)),
        ] {
            for tip in [size(px(90.), px(26.)), size(px(436.), px(62.))] {
                for x in (0..f32::from(window.width) as i32).step_by(9) {
                    for y in (0..f32::from(window.height) as i32).step_by(7) {
                        let pointer = point(px(x as f32), px(y as f32));
                        if video.contains(&pointer) {
                            continue; // Nothing of ours is there.
                        }
                        // As GPUI opens it: down and right of the pointer, or on its other
                        // side where the window ends.
                        let open = |at: Pixels, long: Pixels, end: Pixels| {
                            let past = at + px(1.) + long > end;
                            if past {
                                (at - long - px(1.)).max(px(0.))
                            } else {
                                at + px(1.)
                            }
                        };
                        let at = Bounds::new(
                            point(
                                open(pointer.x, tip.width, window.width),
                                open(pointer.y, tip.height, window.height),
                            ),
                            tip,
                        );
                        let to = Bounds::new(beside(at, video, window), tip);
                        let place = format!("{tip:?} at {pointer:?} in {window:?}: {to:?}");
                        assert!(!to.intersects(&video), "over the video: {place}");
                        assert!(!to.contains(&pointer), "under the pointer: {place}");
                        let inside = Bounds::new(Point::default(), window);
                        assert_eq!(to.intersect(&inside), to, "cut off: {place}");
                        moved += usize::from(to != at);
                    }
                }
            }
        }
        assert!(moved > 1000, "{moved}");
    }

    #[test]
    fn a_tooltip_that_fits_nowhere_beside_the_video_stays() {
        let window = size(px(800.), px(500.));
        let video = area(10., 10., 780., 480.);
        let tip = area(300., 200., 200., 26.);
        assert_eq!(beside(tip, video, window), tip.origin);
    }
}
