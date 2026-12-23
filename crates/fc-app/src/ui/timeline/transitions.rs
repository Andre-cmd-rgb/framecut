//! Transitions on the timeline: selecting, adding and changing them. What fits where is worked
//! out in [`crate::transitions`]; here it becomes edits, notices and marks.

use std::collections::HashSet;

use fc_core::{ClipId, Rounding};
use fc_timeline::{Alignment, Edge, Edit, TransitionId, TransitionKind, TransitionSpec};
use gpui::{Context, MouseDownEvent, Pixels, Point, Window};

use super::edge::EdgeKind;
use super::zones::Zone;
use crate::commands::{self, Command, command_for};
use crate::notice::Notice;
use crate::selection::{EditSide, TimelineSelection, next_clip, previous_clip};
use crate::transitions::{Plan, Refusal, cuts_to_join, plan_add, plan_change, target_cuts};
use crate::ui::menu::{MenuItem, MenuRow};
use crate::ui::value_field::{ValueKey, ValueSpec};
use crate::workspace::{InspectorTab, ViewerMode, Workspace};

/// The longest a transition can be asked to be. What fits is far less.
const MAX_SECONDS: i64 = 3600;

impl Workspace {
    /// The cuts the last command could not use, while its notice says so.
    pub(super) fn refused_cuts(&self) -> &[ClipId] {
        match &self.tl.edit.refused {
            Some((notice, cuts)) if self.notices.number() == Some(*notice) => cuts,
            _ => &[],
        }
    }

    /// Selects one transition; the inspector shows it.
    pub(super) fn select_transition(&mut self, id: TransitionId, cx: &mut Context<Self>) {
        self.selection = TimelineSelection::Transition(id);
        if let Some(from) = self.sequence().transition(id).map(|tr| tr.from) {
            self.focus_track_of(from, cx);
        }
        self.inspector_tab = InspectorTab::Cut;
        self.set_viewer_mode(ViewerMode::Timeline, cx);
        cx.notify();
    }

    /// The selected transition and what it is now.
    pub(crate) fn selected_transition(&self) -> Option<(TransitionId, TransitionSpec)> {
        let tr = self.sequence().transition(self.selection.transition()?)?;
        Some((tr.id, tr.spec()))
    }

    /// A press on a transition selects it; on one of its ends it takes hold of it. A double
    /// click types its duration.
    pub(super) fn transition_pressed(
        &mut self,
        id: TransitionId,
        end: Option<Edge>,
        e: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.select_transition(id, cx);
        if e.click_count >= 2 {
            self.layout.inspector_open = true;
            self.start_typing(ValueKey::TransitionDuration(id), window, cx);
            return;
        }
        let Some(tr) = self.sequence().transition(id) else {
            return;
        };
        if let Some(end) = end {
            let mut moving = self.group(tr.from);
            moving.extend(self.group(tr.to));
            let spec = tr.spec();
            self.start_edge(EdgeKind::Transition { id, spec, end }, moving, e, cx);
        }
    }

    /// The cut a press on `zone` of `clip` is at, by the clip before it.
    pub(super) fn cut_at(&self, clip: ClipId, zone: Zone) -> Option<ClipId> {
        let seq = self.sequence();
        match zone {
            Zone::Body => None,
            Zone::Roll => Some(clip),
            Zone::Edge(Edge::Out) => next_clip(seq, clip).map(|_| clip),
            Zone::Edge(Edge::In) => previous_clip(seq, clip).map(|c| c.id),
        }
    }

    /// Right-click on a cut: selects it and offers what can be put there, or the transition
    /// that is.
    pub(super) fn cut_menu(
        &mut self,
        cut: ClipId,
        at: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let track = self.sequence().track_of(cut);
        if let Some(tr) = track.and_then(|t| t.transition_from(cut)) {
            let id = tr.id;
            return self.transition_menu(id, at, window, cx);
        }
        self.selection = TimelineSelection::EditPoint {
            clip: cut,
            side: EditSide::Both,
        };
        self.focus_track_of(cut, cx);
        self.set_viewer_mode(ViewerMode::Timeline, cx);
        let mac = self.is_mac(cx);
        let row = |label: &'static str, cmd| MenuRow::Item(MenuItem::command(label, cmd, mac));
        let rows = vec![
            row(
                "Add cross-dissolve",
                command_for::<commands::AddCrossDissolve>(),
            ),
            row("Add dip to black", command_for::<commands::AddDipToBlack>()),
            row("Add dip to white", command_for::<commands::AddDipToWhite>()),
            MenuRow::Separator,
            // This cut, not the one nearest the playhead.
            MenuRow::Item(MenuItem {
                run: Some(Workspace::go_to_edit_point),
                ..MenuItem::command(
                    "Select edit point",
                    command_for::<commands::SelectNearestEditPoint>(),
                    mac,
                )
            }),
        ];
        self.open_menu(rows, at, window, cx);
    }

    /// Right-click on a transition: selects it and offers to move or remove it.
    pub(super) fn transition_menu(
        &mut self,
        id: TransitionId,
        at: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.select_transition(id, cx);
        let now = self.selected_transition().map(|(_, spec)| spec.alignment);
        let mac = self.is_mac(cx);
        let place = |label: &'static str, cmd: Option<&'static Command>, alignment| {
            MenuRow::Item(MenuItem::command(label, cmd, mac).checked(now == Some(alignment)))
        };
        let rows = vec![
            MenuRow::Item(MenuItem::command(
                "Remove transition",
                command_for::<commands::DeleteSelection>(),
                mac,
            )),
            MenuRow::Separator,
            place(
                "Centered on cut",
                command_for::<commands::CenterTransition>(),
                Alignment::Center,
            ),
            place(
                "Ends at cut",
                command_for::<commands::EndTransitionAtCut>(),
                Alignment::EndAtCut,
            ),
            place(
                "Starts at cut",
                command_for::<commands::StartTransitionAtCut>(),
                Alignment::StartAtCut,
            ),
        ];
        self.open_menu(rows, at, window, cx);
    }

    fn add_transition(&mut self, kind: TransitionKind, cx: &mut Context<Self>) {
        let at = self.live_time(ViewerMode::Timeline);
        let linked = self.tl.linked;
        let cuts = cuts_to_join(
            self.sequence(),
            &self.selection,
            self.focus_track(),
            at,
            linked,
        );
        self.add_transition_to(&cuts, kind, cx);
    }

    /// Adds a `kind` transition to `cuts`, as far as their clips allow.
    pub(super) fn add_transition_to(
        &mut self,
        cuts: &[ClipId],
        kind: TransitionKind,
        cx: &mut Context<Self>,
    ) {
        let linked = self.tl.linked;
        let plan = self.with_names(cx, |names| plan_add(names, cuts, &kind, linked));
        self.carry_out(plan, cx);
    }

    /// Makes transition `id` like `want`, or as much like it as its clips allow, as one undo
    /// step. Says so when it is not what was asked.
    pub(crate) fn change_transition(
        &mut self,
        id: TransitionId,
        want: TransitionSpec,
        cx: &mut Context<Self>,
    ) {
        let linked = self.tl.linked;
        let plan = self.with_names(cx, |names| plan_change(names, id, want, linked));
        self.carry_out(plan, cx);
    }

    /// Applies what a transition command came to, selects a transition it added and says what
    /// is not as asked. One it changed is left as selected as it was: a duration typed for it
    /// may be applied by the click that selects something else.
    fn carry_out(&mut self, plan: Result<Plan, Refusal>, cx: &mut Context<Self>) {
        let plan = match plan {
            Ok(plan) => plan,
            Err(refusal) => {
                let exists = matches!(refusal, Refusal::Exists(_));
                self.show_message(refusal.text().to_string(), !exists, cx);
                match refusal {
                    Refusal::NoCut => {}
                    Refusal::Exists(id) => self.select_transition(id, cx),
                    Refusal::NoFrames { cuts, .. } => self.mark_refused(cuts),
                }
                return;
            }
        };
        let (adds, unchanged) = match &plan.edit {
            Edit::SetTransition {
                transition, spec, ..
            } => {
                let now = self.sequence().transition(*transition);
                (false, now.is_some_and(|tr| tr.spec() == *spec))
            }
            _ => (true, false),
        };
        if !unchanged && self.apply_edit(plan.edit, cx).is_none() {
            return;
        }
        let made = plan.cuts.first().filter(|_| adds).and_then(|cut| {
            let track = self.sequence().track_of(*cut)?;
            track.transition_from(*cut).map(|tr| tr.id)
        });
        if let Some(id) = made {
            self.select_transition(id, cx);
        }
        if let Some(text) = plan.notice {
            let notice = Notice::info(text);
            let notice = if unchanged {
                notice
            } else {
                notice.with_action("Undo", Workspace::undo)
            };
            self.show_notice(notice, cx);
            self.mark_refused(plan.left_out);
        }
    }

    /// Marks `cuts` for as long as the notice on screen shows.
    fn mark_refused(&mut self, cuts: Vec<ClipId>) {
        self.tl.edit.refused = self.notices.number().map(|n| (n, cuts));
    }

    pub fn add_cross_dissolve(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.add_transition(TransitionKind::CrossDissolve, cx);
    }

    pub fn add_dip_to_black(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.add_transition(TransitionKind::DipToBlack, cx);
    }

    pub fn add_dip_to_white(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.add_transition(TransitionKind::DipToWhite, cx);
    }

    /// Moves the selected transition to one side of its cut, or onto it.
    pub(crate) fn align_transition(&mut self, alignment: Alignment, cx: &mut Context<Self>) {
        match self.selected_transition() {
            None => self.show_message("Select a transition to change.", true, cx),
            Some((id, spec)) if spec.alignment != alignment => {
                self.change_transition(id, spec.with_alignment(alignment), cx)
            }
            Some(_) => {}
        }
    }

    pub fn center_transition(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.align_transition(Alignment::Center, cx);
    }

    pub fn end_transition_at_cut(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.align_transition(Alignment::EndAtCut, cx);
    }

    pub fn start_transition_at_cut(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.align_transition(Alignment::StartAtCut, cx);
    }

    /// Removes the selected transition, or those on the cuts that are meant (as for adding).
    pub fn remove_transition(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        let at = self.live_time(ViewerMode::Timeline);
        let with_linked = self.tl.linked;
        let seq = self.sequence();
        let cuts = target_cuts(seq, &self.selection, self.focus_track(), at, with_linked);
        let cuts: HashSet<ClipId> = cuts.into_iter().collect();
        let edits = seq
            .tracks()
            .flat_map(|t| t.transitions())
            .filter(|tr| cuts.contains(&tr.from))
            .map(|tr| Edit::RemoveTransition {
                transition: tr.id,
                with_linked,
            })
            .collect();
        match crate::workspace::one_step(edits) {
            Some(edit) => {
                self.apply_edit(edit, cx);
            }
            None => self.show_message("Select a transition to remove.", true, cx),
        }
    }

    // ----- The Duration field (see `value_field.rs`) -------------------------------------

    /// A transition's duration in frames, the one on screen while it is changed.
    pub(crate) fn transition_duration(&self, id: TransitionId) -> Option<(ValueSpec, f64)> {
        let tr = self.shown_sequence().transition(id)?;
        let rate = self.rate();
        let second = crate::timecode::nominal_fps(rate);
        let spec = ValueSpec {
            default: second as f64,
            min: 1.0,
            max: (MAX_SECONDS * second) as f64,
            step: 1.0,
            fine: 1.0,
        };
        Some((
            spec,
            rate.frame_at(tr.duration, Rounding::Nearest).max(1) as f64,
        ))
    }

    fn lasting(&self, id: TransitionId, frames: f64) -> Option<TransitionSpec> {
        let spec = self.sequence().transition(id)?.spec();
        // Bounded by the field's range, far inside an i64.
        let duration = self.rate().time_of_frame(frames.round() as i64);
        Some(TransitionSpec { duration, ..spec })
    }

    pub(crate) fn set_transition_duration(
        &mut self,
        id: TransitionId,
        frames: f64,
        cx: &mut Context<Self>,
    ) {
        if let Some(spec) = self.lasting(id, frames) {
            self.change_transition(id, spec, cx);
        }
    }

    /// Shows the transition `frames` long, or as long as fits, while its field is scrubbed.
    pub(crate) fn preview_transition_duration(
        &mut self,
        id: TransitionId,
        frames: f64,
        cx: &mut Context<Self>,
    ) {
        let linked = self.tl.linked;
        let Some(want) = self.lasting(id, frames) else {
            return;
        };
        let plan = self.with_names(cx, |names| plan_change(names, id, want, linked));
        if let Ok(plan) = plan {
            self.preview_edit(Some(&plan.edit), cx);
            self.tl.edit.set_limit(plan.notice);
        }
    }

    /// Ends the field's scrub: the length on screen is applied, or with `apply` false dropped.
    pub(crate) fn end_transition_duration(
        &mut self,
        id: TransitionId,
        apply: bool,
        cx: &mut Context<Self>,
    ) {
        let now = self.transition_duration(id).map(|(_, frames)| frames);
        self.end_preview(cx);
        if let (true, Some(frames)) = (apply, now) {
            self.set_transition_duration(id, frames, cx);
        }
    }
}
