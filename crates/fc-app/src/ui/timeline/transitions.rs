//! Transitions on the timeline: selecting and changing them.

use fc_timeline::TransitionId;
use gpui::Context;

use crate::selection::TimelineSelection;
use crate::workspace::{InspectorTab, Workspace};

impl Workspace {
    /// Selects one transition; the inspector shows it.
    pub(super) fn select_transition(&mut self, id: TransitionId, cx: &mut Context<Self>) {
        self.selection = TimelineSelection::Transition(id);
        self.inspector_tab = InspectorTab::Cut;
        cx.notify();
    }
}
