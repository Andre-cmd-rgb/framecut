//! Cached panels: the heavy parts of the window (the timeline's clip lanes, the media browser,
//! the inspector, the shot strip) as GPUI views that are rebuilt only when what they show
//! changed.
//!
//! GPUI redraws the workspace whenever anything in it changes, including the playhead 30 times
//! a second while playing and every frame of a scrub. A panel is a cached child view: GPUI reuses its last frame unless
//! the panel itself was notified. Each panel watches the workspace and compares a key of
//! everything it draws (the project's revision, the zoom, the selection...) with the key it
//! was last drawn with; only a different key redraws it. So the playhead moving redraws the
//! ruler and the transport, and every panel is reused as it is.
//!
//! A panel draws through the workspace (`Workspace::render_panel`), so its buttons and drags
//! are the workspace's own handlers.

use std::hash::{Hash, Hasher};

use gpui::{
    AnyElement, AppContext, Context, Entity, IntoElement, ParentElement, Render, StyleRefinement,
    Styled, Subscription, WeakEntity, Window, div,
};

use crate::workspace::Workspace;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PanelKind {
    /// Track headers and clip lanes.
    Lanes,
    /// The timeline ruler, without the playhead.
    Ruler,
    MediaBrowser,
    Inspector,
    Shots,
}

pub struct Panel {
    workspace: WeakEntity<Workspace>,
    kind: PanelKind,
    /// The key the panel was last drawn with.
    drawn: Option<u64>,
    _watch: Subscription,
}

impl Panel {
    pub fn new(workspace: &Entity<Workspace>, kind: PanelKind, cx: &mut Context<Self>) -> Panel {
        let watch = cx.observe(workspace, |panel: &mut Panel, ws, cx| {
            let key = ws.read(cx).panel_key(panel.kind, cx);
            if panel.drawn != Some(key) {
                cx.notify();
            }
        });
        Panel {
            workspace: workspace.downgrade(),
            kind,
            drawn: None,
            _watch: watch,
        }
    }
}

impl Render for Panel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(ws) = self.workspace.upgrade() else {
            return div().into_any_element();
        };
        let kind = self.kind;
        let (key, element) = ws.update(cx, |ws, cx| {
            (ws.panel_key(kind, cx), ws.render_panel(kind, window, cx))
        });
        self.drawn = Some(key);
        // The root of a cached view is laid out on its own and shrinks to its content unless
        // it says otherwise.
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(element)
            .into_any_element()
    }
}

/// The panels of one workspace.
pub struct Panels {
    pub lanes: Entity<Panel>,
    pub ruler: Entity<Panel>,
    pub media: Entity<Panel>,
    pub inspector: Entity<Panel>,
    pub shots: Entity<Panel>,
}

impl Panels {
    pub fn new(cx: &mut Context<Workspace>) -> Panels {
        let ws = cx.entity();
        let mut panel = |kind| cx.new(|cx| Panel::new(&ws, kind, cx));
        Panels {
            lanes: panel(PanelKind::Lanes),
            ruler: panel(PanelKind::Ruler),
            media: panel(PanelKind::MediaBrowser),
            inspector: panel(PanelKind::Inspector),
            shots: panel(PanelKind::Shots),
        }
    }

    /// `panel` as a cached element filling the box `style` gives it.
    pub fn element(panel: &Entity<Panel>, style: StyleRefinement) -> AnyElement {
        panel.clone().cached(style).into_any_element()
    }
}

/// A cached panel's box: it fills its parent (the panel's size never depends on its content,
/// which a reused frame doesn't lay out again).
pub fn fill() -> StyleRefinement {
    StyleRefinement::default().size_full()
}

/// Hashes everything a panel draws into its key.
pub struct KeyHasher(std::collections::hash_map::DefaultHasher);

impl KeyHasher {
    pub fn new(kind: PanelKind) -> KeyHasher {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        kind.hash(&mut h);
        KeyHasher(h)
    }

    pub fn add(&mut self, v: impl Hash) -> &mut Self {
        v.hash(&mut self.0);
        self
    }

    pub fn add_f64(&mut self, v: f64) -> &mut Self {
        v.to_bits().hash(&mut self.0);
        self
    }

    pub fn add_f32(&mut self, v: f32) -> &mut Self {
        v.to_bits().hash(&mut self.0);
        self
    }

    pub fn finish(&self) -> u64 {
        self.0.finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_tell_states_apart() {
        let key = |kind, a: u64, f: f64| {
            let mut h = KeyHasher::new(kind);
            h.add(a).add_f64(f);
            h.finish()
        };
        assert_eq!(key(PanelKind::Lanes, 1, 0.5), key(PanelKind::Lanes, 1, 0.5));
        assert_ne!(key(PanelKind::Lanes, 1, 0.5), key(PanelKind::Lanes, 2, 0.5));
        assert_ne!(
            key(PanelKind::Lanes, 1, 0.5),
            key(PanelKind::Lanes, 1, 0.25)
        );
        assert_ne!(
            key(PanelKind::Lanes, 1, 0.5),
            key(PanelKind::Inspector, 1, 0.5)
        );
    }
}
