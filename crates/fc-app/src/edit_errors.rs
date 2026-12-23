//! Plain words for refused edits. The model's own messages name clips and tracks by ID
//! (`clip#12`); these name them as the timeline does (`A001_06150832_C075`, `V1`) and say
//! what to do about it.

use std::collections::HashSet;

use fc_core::{ClipId, FrameRate, MediaId, Rounding, TrackId};
use fc_timeline::{Edit, EditError, Project, Sequence, TrackKind};

use crate::media::MediaItem;
use crate::names;
use crate::timecode::{copy_frames, copy_time};

/// What the copy needs to name things.
#[derive(Debug, Clone, Copy)]
pub struct ErrorNames<'a> {
    pub project: &'a Project,
    pub seq: usize,
    pub media: &'a [MediaItem],
    /// The shortcut that turns linked selection off, as the UI shows it (`Ctrl+Shift+L`).
    pub linked_keys: &'a str,
}

impl ErrorNames<'_> {
    fn sequence(&self) -> Option<&Sequence> {
        self.project.sequence(self.seq)
    }

    fn rate(&self) -> FrameRate {
        self.sequence()
            .map_or(FrameRate::FPS_24, Sequence::frame_rate)
    }

    fn clip(&self, id: ClipId) -> Option<String> {
        let clip = self.sequence()?.clip(id)?;
        Some(names::clip_name(clip, self.media, self.project))
    }

    /// The clip's name, or `fallback` for one that is not on the timeline.
    pub fn clip_or(&self, id: ClipId, fallback: &str) -> String {
        self.clip(id).unwrap_or_else(|| fallback.into())
    }

    fn media(&self, id: MediaId) -> Option<String> {
        if let Some(item) = self.media.iter().find(|m| m.id == id) {
            return Some(item.name.clone());
        }
        let m = self.project.media_ref(id)?;
        Some(crate::project_file::name_of(&m.path))
    }

    fn track(&self, id: TrackId) -> String {
        let label = self
            .sequence()
            .map(|s| names::track_title(s, id))
            .unwrap_or_default();
        if label.is_empty() {
            "That track".to_string()
        } else {
            label
        }
    }
}

/// Clips and tracks an edit names itself (not the linked clips it moves along).
fn named(edit: &Edit, seq: Option<&Sequence>, clips: &mut Vec<ClipId>, tracks: &mut Vec<TrackId>) {
    match edit {
        Edit::Split { clip, .. }
        | Edit::Trim { clip, .. }
        | Edit::Roll { clip, .. }
        | Edit::RippleTrim { clip, .. }
        | Edit::Slip { clip, .. }
        | Edit::Slide { clip, .. }
        | Edit::RippleDelete { clip, .. }
        | Edit::SetSpeed { clip, .. }
        | Edit::SetOperations { clip, .. }
        | Edit::AddTransition { clip, .. }
        | Edit::SetGenerator { clip, .. }
        | Edit::SetOpacity { clip, .. }
        | Edit::SetGain { clip, .. } => clips.push(*clip),
        Edit::Move { clip, track, .. } => {
            clips.push(*clip);
            tracks.extend(*track);
        }
        Edit::Delete { clips: c, .. } | Edit::Link { clips: c } | Edit::Unlink { clips: c } => {
            clips.extend(c)
        }
        Edit::SetTransition { transition, .. } | Edit::RemoveTransition { transition, .. } => {
            if let Some(tr) = seq.and_then(|s| s.transition(*transition)) {
                clips.extend([tr.from, tr.to]);
            }
        }
        Edit::Append { tracks: t, .. }
        | Edit::Insert { tracks: t, .. }
        | Edit::Overwrite { tracks: t, .. }
        | Edit::PlaceGenerator { tracks: t, .. } => tracks.extend(t),
        Edit::Paste { tracks: t, .. } => tracks.extend(t.iter().flatten()),
        Edit::RemoveTrack { track }
        | Edit::SetTrackFlags { track, .. }
        | Edit::RenameTrack { track, .. } => tracks.push(*track),
        Edit::Batch { edits } => {
            for e in edits {
                named(e, seq, clips, tracks);
            }
        }
        _ => {}
    }
}

/// The status bar's words for `e`, refused while applying `edit`.
pub fn edit_error_text(edit: &Edit, e: &EditError, names: &ErrorNames) -> String {
    let seq = names.sequence();
    let mut clips = Vec::new();
    let mut tracks = Vec::new();
    named(edit, seq, &mut clips, &mut tracks);
    let clip_or = |id: ClipId, fallback: &str| names.clip_or(id, fallback);
    let rate = names.rate();
    match e {
        EditError::TrackLocked(t) => {
            let ids: HashSet<ClipId> = clips.iter().copied().collect();
            let on_it = seq
                .and_then(|s| s.track(*t))
                .is_some_and(|t| t.clips().iter().any(|c| ids.contains(&c.id)));
            let follower = !tracks.contains(t) && !clips.is_empty() && !on_it;
            let track = names.track(*t);
            if follower {
                let what = match seq.and_then(|s| s.track(*t)).map(|t| t.kind()) {
                    Some(TrackKind::Video) => "picture",
                    _ => "sound",
                };
                format!(
                    "{track} is locked, so the linked {what} can't follow. Unlock {track}, or \
                     turn off linked selection ({}).",
                    names.linked_keys
                )
            } else {
                format!("{track} is locked. Unlock it to edit its clips.")
            }
        }
        EditError::Overlap {
            track,
            first,
            second,
        } => format!(
            "No room: {} and {} would overlap on {}.",
            clip_or(*first, "the new clip"),
            clip_or(*second, "the new clip"),
            names.track(*track)
        ),
        EditError::OutsideMedia { media, .. } => {
            let clip = seq
                .and_then(|s| {
                    let there = s.clips_of(&clips);
                    there.into_iter().find(|(_, c)| c.media == *media)
                })
                .and_then(|(_, c)| names.clip(c.id))
                .or_else(|| names.media(*media))
                .unwrap_or_else(|| "The clip".into());
            if clips.is_empty() {
                format!("{clip} is shorter than the part of it to place.")
            } else {
                format!("{clip} has no more frames on that side.")
            }
        }
        EditError::NotAdjacent(c) => format!(
            "No clip starts where {} ends, so there is no cut to change.",
            clip_or(*c, "the clip")
        ),
        EditError::NotEnoughHandles {
            clip,
            edge,
            needed,
            available,
            ..
        } => {
            format!(
                "{} has {} of spare frames {}; the transition needs {}.",
                clip_or(*clip, "The clip"),
                copy_time(*available, rate),
                crate::transitions::side_of(*edge),
                copy_frames(rate.frame_at(*needed, Rounding::Up), rate)
            )
        }
        EditError::TransitionDoesNotFit { clip, .. } => format!(
            "{} is too short for its transitions.",
            clip_or(*clip, "The clip")
        ),
        EditError::TransitionExists(_) => "That cut already has a transition.".to_string(),
        EditError::InvalidFade { clip } => format!(
            "The fades of {} can't be longer than the clip.",
            clip_or(*clip, "the clip")
        ),
        EditError::SequenceNotEmpty => {
            "The frame rate is fixed once there are shots on the timeline.".to_string()
        }
        EditError::EmptyClip => "A clip must keep at least one frame.".to_string(),
        EditError::EmptyTransition => "A transition must last at least one frame.".to_string(),
        EditError::NegativeTime(_) => "Nothing can start before the timeline does.".to_string(),
        EditError::RippleConflict(track) => format!(
            "This ripple can't keep the linked clips on {} together. Trim without ripple, or \
             unlink them first.",
            names.track(*track)
        ),
        EditError::BreaksSync { moved, partner } => format!(
            "This ripple would move {} out of sync with its linked {}. Trim without ripple, or \
             unlink them first.",
            clip_or(*moved, "the clip"),
            clip_or(*partner, "clip")
        ),
        EditError::TimeOutOfRange(_) => format!(
            "That would reach more than {} hours into the timeline or its media, beyond what \
             Framecut supports.",
            longest_hours()
        ),
        EditError::Overflow => "That would put a clip at a time too finely divided to keep \
                                exactly. Move or trim it by whole frames first."
            .to_string(),
        EditError::TooComplex { limit, .. } => format!(
            "A clip can't hold that much: with more than {limit} effects, or settings nested \
             that deep, the project could not be saved."
        ),
        other => format!("{}: {other}", edit.label()),
    }
}

/// [`fc_timeline::MAX_TIME`] in whole hours, as copy says it: `18,641`.
fn longest_hours() -> String {
    // Display only: no media is timed with it.
    let hours = (fc_timeline::MAX_TIME.as_secs_f64() / 3600.0).floor() as u64;
    let digits = hours.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use fc_core::Time;
    use fc_timeline::{Alignment, Edge, NewClip, Opacity, TrackFlags, TransitionSpec};

    struct Fixture {
        project: Project,
        media: Vec<MediaItem>,
    }

    impl Fixture {
        fn new() -> Fixture {
            let d = crate::demo::demo();
            Fixture {
                project: d.project,
                media: d.media,
            }
        }

        fn names(&self) -> ErrorNames<'_> {
            ErrorNames {
                project: &self.project,
                seq: 0,
                media: &self.media,
                linked_keys: "Ctrl+Shift+L",
            }
        }

        fn seq(&self) -> &Sequence {
            self.project.sequence(0).unwrap()
        }

        fn track(&self, kind: TrackKind, n: usize) -> TrackId {
            self.seq().tracks_of(kind).nth(n).unwrap().id()
        }

        fn clips(&self, kind: TrackKind, n: usize) -> Vec<ClipId> {
            self.seq()
                .tracks_of(kind)
                .nth(n)
                .unwrap()
                .clips()
                .iter()
                .map(|c| c.id)
                .collect()
        }

        /// Applies `edit` to a copy and returns the copy for its refusal.
        fn refuse(&self, edit: Edit) -> String {
            let mut p = self.project.clone();
            let e = p.apply(0, edit.clone()).expect_err("the edit is refused");
            let text = edit_error_text(&edit, &e, &self.names());
            assert!(
                !text.contains("clip#") && !text.contains("track#") && !text.contains("media#"),
                "{text}"
            );
            text
        }

        fn lock(&mut self, track: TrackId) {
            self.project
                .apply(
                    0,
                    Edit::SetTrackFlags {
                        track,
                        flags: TrackFlags {
                            locked: true,
                            ..TrackFlags::default()
                        },
                    },
                )
                .unwrap();
        }
    }

    fn frames(n: i64) -> Time {
        FrameRate::FPS_24.time_of_frame(n)
    }

    #[test]
    fn locked_tracks_say_which_and_why() {
        let mut f = Fixture::new();
        let v1 = f.clips(TrackKind::Video, 0);
        let a1 = f.track(TrackKind::Audio, 0);
        f.lock(a1);
        // The picture is on V1; its linked sound on A1 can't follow.
        let text = f.refuse(Edit::Trim {
            clip: v1[0],
            edge: Edge::Out,
            delta: -frames(2),
            with_linked: true,
        });
        assert_eq!(
            text,
            "A1 is locked, so the linked sound can't follow. Unlock A1, or turn off linked \
             selection (Ctrl+Shift+L)."
        );
        // The sound itself.
        let sound = f.clips(TrackKind::Audio, 0);
        let text = f.refuse(Edit::Trim {
            clip: sound[0],
            edge: Edge::Out,
            delta: -frames(2),
            with_linked: false,
        });
        assert_eq!(text, "A1 is locked. Unlock it to edit its clips.");
        // A locked video track under a linked sound edit names the picture.
        let mut f = Fixture::new();
        let v1_track = f.track(TrackKind::Video, 0);
        f.lock(v1_track);
        let sound = f.clips(TrackKind::Audio, 0);
        let text = f.refuse(Edit::Trim {
            clip: sound[0],
            edge: Edge::Out,
            delta: -frames(2),
            with_linked: true,
        });
        assert!(
            text.starts_with("V1 is locked, so the linked picture"),
            "{text}"
        );
    }

    #[test]
    fn overlaps_frames_and_cuts() {
        let f = Fixture::new();
        let v1 = f.clips(TrackKind::Video, 0);
        let seq = f.seq();
        // Moving the second shot onto the first.
        let first_start = seq.clip(v1[0]).unwrap().timeline_start;
        let text = f.refuse(Edit::Move {
            clip: v1[1],
            to: first_start,
            track: None,
            with_linked: false,
        });
        assert!(text.starts_with("No room: "), "{text}");
        assert!(text.ends_with(" would overlap on V1."), "{text}");
        assert!(
            text.contains("Arrival") && text.contains("Market"),
            "{text}"
        );

        // The last shot ends 8:18 into a 16 s file: it can't open by 8 s more.
        let last = *v1.last().unwrap();
        let text = f.refuse(Edit::Trim {
            clip: last,
            edge: Edge::Out,
            delta: frames(24 * 8),
            with_linked: false,
        });
        assert_eq!(text, "Lagoon has no more frames on that side.");

        // It has nothing after it either.
        let text = f.refuse(Edit::Roll {
            clip: last,
            delta: frames(1),
            with_linked: false,
        });
        assert_eq!(
            text,
            "No clip starts where Lagoon ends, so there is no cut to change."
        );

        let text = f.refuse(Edit::Trim {
            clip: v1[0],
            edge: Edge::Out,
            delta: -seq.clip(v1[0]).unwrap().duration,
            with_linked: false,
        });
        assert_eq!(text, "A clip must keep at least one frame.");
    }

    #[test]
    fn transitions_name_the_clip_and_the_handles() {
        let f = Fixture::new();
        let v1 = f.clips(TrackKind::Video, 0);
        // Market starts 3 s into its media. A 4 s dissolve ending at the cut starts Market
        // 4 s early.
        let text = f.refuse(Edit::AddTransition {
            clip: v1[0],
            transition: TransitionSpec::cross_dissolve(frames(96))
                .with_alignment(Alignment::EndAtCut),
            with_linked: false,
        });
        assert_eq!(
            text,
            "Market has 3:00 of spare frames before its in point; the transition needs 4:00."
        );

        let mut p = f.project.clone();
        p.apply(
            0,
            Edit::AddTransition {
                clip: v1[0],
                transition: TransitionSpec::cross_dissolve(frames(24)),
                with_linked: false,
            },
        )
        .unwrap();
        let g = Fixture {
            project: p,
            media: f.media.clone(),
        };
        let text = g.refuse(Edit::AddTransition {
            clip: v1[0],
            transition: TransitionSpec::cross_dissolve(frames(12)),
            with_linked: false,
        });
        assert_eq!(text, "That cut already has a transition.");
        // Shortening Market below what its dissolve needs.
        let market = g.seq().clip(v1[1]).unwrap().duration;
        let text = g.refuse(Edit::Trim {
            clip: v1[1],
            edge: Edge::Out,
            delta: -(market - frames(4)),
            with_linked: false,
        });
        assert_eq!(text, "Market is too short for its transitions.");
    }

    #[test]
    fn fades_and_everything_else() {
        let f = Fixture::new();
        let v1 = f.clips(TrackKind::Video, 0);
        let long = f.seq().clip(v1[0]).unwrap().duration;
        let text = f.refuse(Edit::SetOpacity {
            clip: v1[0],
            opacity: Opacity {
                value: 1.0,
                fade_in: long,
                fade_out: long,
            },
        });
        assert_eq!(text, "The fades of Arrival can't be longer than the clip.");

        // Errors the table doesn't cover keep the model's words after the edit's name.
        let e = EditError::NoTarget;
        let edit = Edit::Delete {
            clips: Vec::new(),
            with_linked: false,
        };
        assert_eq!(
            edit_error_text(&edit, &e, &f.names()),
            "Delete: the edit names no tracks or clips"
        );
        // A clip that isn't in the sequence yet (one being placed) is "the new clip".
        let e = EditError::Overlap {
            track: f.track(TrackKind::Video, 0),
            first: v1[0],
            second: ClipId(9999),
        };
        let edit = Edit::Overwrite {
            tracks: vec![f.track(TrackKind::Video, 0)],
            at: Time::ZERO,
            clip: NewClip::new(MediaId(0), Time::ZERO, frames(10)),
        };
        assert_eq!(
            edit_error_text(&edit, &e, &f.names()),
            "No room: Arrival and the new clip would overlap on V1."
        );
    }

    /// A ripple that would leave a J-cut's sound behind, and times beyond what Framecut
    /// supports, say what happened and what to do.
    #[test]
    fn sync_and_range_refusals() {
        let f = Fixture::new();
        let v1 = f.clips(TrackKind::Video, 0);
        let a1 = f.clips(TrackKind::Audio, 0);
        let edit = Edit::RippleDelete {
            clip: v1[0],
            with_linked: false,
        };
        let e = EditError::BreaksSync {
            moved: v1[1],
            partner: a1[1],
        };
        let text = edit_error_text(&edit, &e, &f.names());
        assert!(
            text.starts_with("This ripple would move Market out of sync with its linked "),
            "{text}"
        );
        assert!(
            text.ends_with("Trim without ripple, or unlink them first."),
            "{text}"
        );
        assert!(!text.contains("clip#"), "{text}");

        let e = EditError::TimeOutOfRange(fc_timeline::MAX_TIME);
        let text = edit_error_text(&edit, &e, &f.names());
        assert_eq!(
            text,
            "That would reach more than 18,641 hours into the timeline or its media, beyond \
             what Framecut supports."
        );
        assert_eq!(longest_hours(), "18,641");

        let text = edit_error_text(&edit, &EditError::Overflow, &f.names());
        assert!(
            text.ends_with("Move or trim it by whole frames first."),
            "{text}"
        );
        let e = EditError::TooComplex {
            what: "operations on a clip",
            limit: 1000,
        };
        let text = edit_error_text(&edit, &e, &f.names());
        assert!(text.contains("more than 1000 effects"), "{text}");
    }
}
