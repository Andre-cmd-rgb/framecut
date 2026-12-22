//! Drags of clips and their edges. A drag shows what it would do and applies exactly one edit
//! when it ends, so it is one undo step; cancelled, it leaves no trace.

use std::collections::HashMap;

use fc_core::{ClipId, Rounding, Time, TrackId};
use fc_timeline::{Edge, Edit, TransitionId};
use gpui::{Context, Modifiers, MouseDownEvent, Pixels, Point};

use super::DRAG_START_PX;
use crate::edit_preview::PreviewCache;
use crate::timescale::{snap_range, snap_to, snap_to_frame};
use crate::workspace::Workspace;

#[derive(Debug, Clone, PartialEq)]
pub enum TimelineDrag {
    /// Scrubbing the playhead on the ruler or in empty lane space.
    Playhead,
    Move {
        clip: ClipId,
        start: Point<Pixels>,
        orig_start: Time,
        delta: Time,
        track: TrackId,
        target: TrackId,
        /// The clip and, with linked selection, its partners.
        moving: Vec<ClipId>,
        active: bool,
    },
    Trim {
        clip: ClipId,
        edge: Edge,
        start_x: Pixels,
        delta: Time,
        moving: Vec<ClipId>,
    },
}

/// Where a clip is drawn while a drag previews a change.
#[derive(Debug, Clone, Copy)]
pub(super) struct Placement {
    pub track: TrackId,
    pub start: Time,
    pub duration: Time,
}

/// What editing on the timeline keeps besides the drag itself.
#[derive(Debug, Default)]
pub struct EditUi {
    /// What the drag's edit would do, worked out once per frame-snapped change.
    preview: PreviewCache,
    /// Transitions that edit would remove, drawn as going.
    pub(super) removing: Vec<TransitionId>,
}

impl EditUi {
    /// Forgets the drag that ended.
    fn end_drag(&mut self) {
        self.preview.clear();
        self.removing.clear();
    }
}

impl Workspace {
    /// Edges of clips not in `except`, plus the playhead and zero.
    fn snap_targets(&self, except: &[ClipId]) -> Vec<Time> {
        let mut v: Vec<Time> = self
            .sequence()
            .tracks()
            .flat_map(|t| t.clips())
            .filter(|c| !except.contains(&c.id))
            .flat_map(|c| [c.timeline_start, c.timeline_end()])
            .collect();
        v.push(self.playhead);
        v.push(Time::ZERO);
        v
    }

    pub(super) fn start_clip_drag(
        &mut self,
        clip: ClipId,
        e: &MouseDownEvent,
        cx: &mut Context<Self>,
    ) {
        let seq = self.sequence();
        let (Some(c), Some(track)) = (seq.clip(clip), seq.track_of(clip)) else {
            return;
        };
        if track.flags().locked {
            return;
        }
        let toggle = e.modifiers.shift || e.modifiers.control || e.modifiers.platform;
        let moving = if self.tl.linked {
            seq.linked(clip)
        } else {
            vec![clip]
        };
        let (orig_start, track_id) = (c.timeline_start, track.id());
        self.select_clip(clip, toggle, cx);
        if !toggle {
            self.tl.drag = Some(TimelineDrag::Move {
                clip,
                start: e.position,
                orig_start,
                delta: Time::ZERO,
                track: track_id,
                target: track_id,
                moving,
                active: false,
            });
        }
    }

    pub(super) fn start_trim(
        &mut self,
        clip: ClipId,
        edge: Edge,
        e: &MouseDownEvent,
        cx: &mut Context<Self>,
    ) {
        let seq = self.sequence();
        if seq.track_of(clip).is_none_or(|t| t.flags().locked) {
            return;
        }
        let moving = if self.tl.linked {
            seq.linked(clip)
        } else {
            vec![clip]
        };
        self.select_clip(clip, false, cx);
        self.tl.drag = Some(TimelineDrag::Trim {
            clip,
            edge,
            start_x: e.position.x,
            delta: Time::ZERO,
            moving,
        });
    }

    pub fn timeline_drag_move(
        &mut self,
        pos: Point<Pixels>,
        modifiers: Modifiers,
        cx: &mut Context<Self>,
    ) {
        let Some(drag) = self.tl.drag.clone() else {
            return;
        };
        let rate = self.rate();
        let scale = self.tl.scale;
        // Alt (Option) turns snapping off for one drag, as in most editors.
        let snapping = self.tl.snapping && !modifiers.alt;
        match drag {
            TimelineDrag::Playhead => self.scrub_to_x(pos.x, modifiers, cx),
            TimelineDrag::Move {
                clip,
                start,
                orig_start,
                track,
                target,
                moving,
                active,
                ..
            } => {
                let d = pos - start;
                if !active
                    && f32::from(d.x).abs() < DRAG_START_PX
                    && f32::from(d.y).abs() < DRAG_START_PX
                {
                    return;
                }
                let seq = self.sequence();
                let Some(c) = seq.clip(clip) else { return };
                let earliest = moving
                    .iter()
                    .filter_map(|id| seq.clip(*id))
                    .map(|c| c.timeline_start)
                    .min()
                    .unwrap_or(orig_start);
                let frames = scale.frames_for_dx(f64::from(f32::from(d.x)));
                let mut new_start = orig_start + rate.time_of_frame(frames);
                if snapping {
                    let targets = self.snap_targets(&moving);
                    new_start = snap_range(new_start, c.duration, &targets, self.snap_threshold());
                    new_start = snap_to_frame(new_start, rate, Rounding::Nearest);
                }
                // Nothing that moves may start before zero.
                let min_delta = -(earliest - Time::ZERO);
                let delta = (new_start - orig_start).max(min_delta);
                let kind = seq.track(track).map(|t| t.kind());
                let new_target = match self.row_at_y(pos.y) {
                    Some((id, k))
                        if Some(k) == kind && !seq.track(id).is_some_and(|t| t.flags().locked) =>
                    {
                        id
                    }
                    _ => target,
                };
                if let Some(TimelineDrag::Move {
                    delta: dl,
                    target: tg,
                    active: ac,
                    ..
                }) = &mut self.tl.drag
                {
                    let changed = *dl != delta || *tg != new_target || !*ac;
                    *dl = delta;
                    *tg = new_target;
                    *ac = true;
                    if changed {
                        self.preview_drag();
                        cx.notify();
                    }
                }
            }
            TimelineDrag::Trim {
                clip,
                edge,
                start_x,
                moving,
                ..
            } => {
                let seq = self.sequence();
                let (Some(c), Some(t)) = (seq.clip(clip), seq.track_of(clip)) else {
                    return;
                };
                let frames = scale.frames_for_dx(f64::from(f32::from(pos.x - start_x)));
                let mut delta = rate.time_of_frame(frames);
                let one = rate.frame_duration();
                let idx = t.clips().iter().position(|x| x.id == clip).unwrap_or(0);
                let media_len = self.project.media_ref(c.media).and_then(|m| m.duration);
                let speed = c.speed;
                let as_frames_down = |time: Time| {
                    rate.time_of_frame(rate.frame_at(time.max(Time::ZERO), Rounding::Down))
                };
                match edge {
                    Edge::In => {
                        let mut edge_t = c.timeline_start + delta;
                        if snapping {
                            let targets = self.snap_targets(&moving);
                            edge_t = snap_to(edge_t, &targets, self.snap_threshold()).0;
                            delta =
                                snap_to_frame(edge_t, rate, Rounding::Nearest) - c.timeline_start;
                        }
                        let prev_end = idx
                            .checked_sub(1)
                            .map_or(Time::ZERO, |i| t.clips()[i].timeline_end());
                        // Source available before the in point, in timeline time.
                        let head = Time::from_seconds(c.source_in.seconds() / speed);
                        let max_ext = as_frames_down((c.timeline_start - prev_end).min(head));
                        delta = delta.max(-max_ext).min(c.duration - one);
                    }
                    Edge::Out => {
                        let mut edge_t = c.timeline_end() + delta;
                        if snapping {
                            let targets = self.snap_targets(&moving);
                            edge_t = snap_to(edge_t, &targets, self.snap_threshold()).0;
                            delta =
                                snap_to_frame(edge_t, rate, Rounding::Nearest) - c.timeline_end();
                        }
                        let next_start = t.clips().get(idx + 1).map(|n| n.timeline_start);
                        let mut max_ext = next_start.map(|n| n - c.timeline_end());
                        if let Some(len) = media_len {
                            let tail = Time::from_seconds((len - c.source_out()).seconds() / speed);
                            max_ext = Some(max_ext.map_or(tail, |m| m.min(tail)));
                        }
                        if let Some(m) = max_ext {
                            delta = delta.min(as_frames_down(m));
                        }
                        delta = delta.max(-(c.duration - one));
                    }
                }
                if let Some(TimelineDrag::Trim { delta: dl, .. }) = &mut self.tl.drag
                    && *dl != delta
                {
                    *dl = delta;
                    self.preview_drag();
                    cx.notify();
                }
            }
        }
    }

    pub fn timeline_drag_end(&mut self, cx: &mut Context<Self>) {
        let edit = self.drag_edit();
        let Some(drag) = self.tl.drag.take() else {
            return;
        };
        if drag == TimelineDrag::Playhead {
            self.tl.autoscroll = None;
            self.tl.autoscroll_over = 0.0;
            self.tl.scrub_targets = Vec::new();
            // The exact final frame, at once.
            self.flush_seek();
        }
        self.tl.edit.end_drag();
        if let Some(edit) = edit {
            self.apply_edit(edit, cx);
        }
        cx.notify();
    }

    /// Stops the drag in progress without applying it. Returns whether there was one.
    pub fn cancel_drag(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(drag) = self.tl.drag.take() else {
            return false;
        };
        if drag == TimelineDrag::Playhead {
            // The playhead stays where it was taken.
            self.tl.autoscroll = None;
            self.tl.autoscroll_over = 0.0;
            self.tl.scrub_targets = Vec::new();
            self.flush_seek();
        }
        self.tl.edit.end_drag();
        cx.notify();
        true
    }

    /// The edit the drag would apply if it ended now; `None` when that changes nothing.
    fn drag_edit(&self) -> Option<Edit> {
        let with_linked = self.tl.linked;
        match self.tl.drag.as_ref()? {
            TimelineDrag::Playhead => None,
            &TimelineDrag::Move {
                clip,
                orig_start,
                delta,
                track,
                target,
                active,
                ..
            } => (active && (delta != Time::ZERO || target != track)).then(|| Edit::Move {
                clip,
                to: orig_start + delta,
                track: (target != track).then_some(target),
                with_linked,
            }),
            &TimelineDrag::Trim {
                clip, edge, delta, ..
            } => (delta != Time::ZERO).then_some(Edit::Trim {
                clip,
                edge,
                delta,
                with_linked,
            }),
        }
    }

    /// Asks the model which transitions the drag's edit would remove, after it changed.
    fn preview_drag(&mut self) {
        self.tl.edit.removing = self
            .drag_edit()
            .and_then(|edit| {
                let generation = self.file.generation();
                let result = self
                    .tl
                    .edit
                    .preview
                    .get(&self.project, generation, self.seq, &edit);
                result.as_ref().ok()
            })
            .map(|(_, created)| created.removed_transitions.clone())
            .unwrap_or_default();
    }

    /// Clips whose drawn position differs from the project because of a drag.
    pub(super) fn drag_placements(&self) -> HashMap<ClipId, Placement> {
        let mut out = HashMap::new();
        let seq = self.sequence();
        match &self.tl.drag {
            Some(TimelineDrag::Move {
                clip,
                delta,
                target,
                moving,
                active: true,
                ..
            }) => {
                for id in moving {
                    if let (Some(c), Some(t)) = (seq.clip(*id), seq.track_of(*id)) {
                        out.insert(
                            *id,
                            Placement {
                                track: if id == clip { *target } else { t.id() },
                                start: c.timeline_start + *delta,
                                duration: c.duration,
                            },
                        );
                    }
                }
            }
            Some(TimelineDrag::Trim {
                edge,
                delta,
                moving,
                ..
            }) => {
                for id in moving {
                    if let (Some(c), Some(t)) = (seq.clip(*id), seq.track_of(*id)) {
                        let (start, duration) = match edge {
                            Edge::In => (c.timeline_start + *delta, c.duration - *delta),
                            Edge::Out => (c.timeline_start, c.duration + *delta),
                        };
                        out.insert(
                            *id,
                            Placement {
                                track: t.id(),
                                start,
                                duration,
                            },
                        );
                    }
                }
            }
            _ => {}
        }
        out
    }
}
