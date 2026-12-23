//! The project's source files after they were read: noticing that they changed on disk while
//! the project is open, and taking sources out of the project.
//!
//! Files are looked at when the user comes back to Framecut's window, since that is when they
//! may have been replaced, moved or connected in another program. Nothing polls. Only their size
//! and time are read, off the UI thread, and only files that differ are read again: another
//! file at a source's path is then flagged, never used in its place.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use fc_catalog::identity::read_slices;
use fc_catalog::{FileStamp, SavedSource, SourceIdentity};
use fc_core::MediaId;
use fc_timeline::Project;
use gpui::{Context, Window};

use crate::media::SourceState;
use crate::notice::Notice;
use crate::workspace::Workspace;

/// What a source's files were when they were last read.
#[derive(Debug)]
enum Seen {
    /// It is in use: its file, and its camera proxy.
    Used {
        original: FileStamp,
        proxy: Option<(PathBuf, FileStamp)>,
    },
    /// Nothing was at its path.
    Missing,
    /// Something at its path can't be used. The source is back once its content is.
    Other(Option<SourceIdentity>),
}

/// A source to look at, by its path in the project.
#[derive(Debug)]
struct Watched {
    media: MediaId,
    path: PathBuf,
    seen: Seen,
}

impl Watched {
    /// Whether the source has to be read again. Reads the file's size and time, and its ends
    /// only when it could not be used before.
    fn is_stale(&self) -> bool {
        let differs = |path: &Path, stamp: &FileStamp| match FileStamp::read(path) {
            Ok(now) => now != *stamp,
            Err(e) => {
                if e.kind() != ErrorKind::NotFound {
                    log::warn!("cannot look at {}: {e}", path.display());
                }
                true
            }
        };
        match &self.seen {
            Seen::Used { original, proxy } => {
                differs(&self.path, original)
                    || proxy.as_ref().is_some_and(|(p, stamp)| differs(p, stamp))
            }
            Seen::Missing => self.path.is_file(),
            Seen::Other(identity) => identity
                .as_ref()
                .is_some_and(|i| read_slices(&self.path).is_ok_and(|now| i.same_slices(&now))),
        }
    }
}

/// How many clips of the project show or play `media`.
fn uses(project: &Project, media: MediaId) -> usize {
    project
        .sequences()
        .iter()
        .flat_map(|s| s.tracks())
        .flat_map(|t| t.clips())
        .filter(|c| c.media == media)
        .count()
}

/// Why sources that clips use stay. `used`: a name with how many clips use it, for each.
fn in_use_text(used: &[(String, usize)]) -> String {
    let clips = |n: usize| match n {
        1 => "1 clip on the timeline uses it".to_string(),
        n => format!("{n} clips on the timeline use it"),
    };
    match used {
        [(name, n)] => {
            format!(
                "{name} can't be removed: {}. Delete them there first.",
                clips(*n)
            )
        }
        many => format!(
            "{} of the selected files can't be removed: clips on the timeline use them. Delete \
             those first.",
            many.len()
        ),
    }
}

impl Workspace {
    /// The user came back to the window: looks whether the project's files, LUTs included, are
    /// still what was read. One look at a time; it ends on its own.
    pub(crate) fn look_at_sources(&mut self, cx: &mut Context<Self>) {
        if !self.bin.bad_luts.is_empty() {
            self.check_luts(cx);
        }
        if let Some(hub) = &self.hub {
            hub.look_at_luts();
        }
        let watched: Vec<Watched> = self
            .media
            .iter()
            .filter_map(|m| {
                let seen = match m.state {
                    SourceState::Checking => return None,
                    SourceState::Ready => {
                        let entry = self.library.catalog.get(m.id)?;
                        let proxy = entry.proxy.as_ref();
                        Seen::Used {
                            original: entry.original.stamp,
                            proxy: proxy
                                .and_then(|p| Some((p.path.clone(), p.file.as_ref()?.stamp))),
                        }
                    }
                    SourceState::Missing => Seen::Missing,
                    SourceState::Unreadable(_) | SourceState::Changed(_) => Seen::Other(
                        SavedSource::from_metadata(&self.project.media_ref(m.id)?.metadata)
                            .identity,
                    ),
                };
                Some(Watched {
                    media: m.id,
                    path: m.path.clone(),
                    seen,
                })
            })
            .collect();
        if watched.is_empty() || self.bin.look_task.is_some() {
            return;
        }
        let looking = cx.background_executor().spawn(async move {
            let stale = watched.into_iter().filter(Watched::is_stale);
            stale.map(|w| (w.media, w.path)).collect::<Vec<_>>()
        });
        self.bin.look_task = Some(cx.spawn(async move |this, cx| {
            let stale = looking.await;
            let _ = this.update(cx, |this, cx| {
                this.bin.look_task = None;
                // Not those that were relinked, removed or read again meanwhile.
                let stale: Vec<MediaId> = stale
                    .into_iter()
                    .filter(|(id, path)| {
                        this.media_item(*id)
                            .is_some_and(|m| m.path == *path && m.state != SourceState::Checking)
                    })
                    .map(|(id, _)| id)
                    .collect();
                if !stale.is_empty() {
                    log::info!("{} source files changed on disk", stale.len());
                    this.read_again(&stale, cx);
                }
            });
        }));
    }

    /// Takes the clips selected in the media browser out of the project, as one undo step.
    /// Their files stay where they are. Those the timeline uses are refused by name.
    pub fn remove_media(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        // A key held on removed what it was pressed for: not the clips selected after that.
        if self.held_keys.holds_delete() {
            return;
        }
        let chosen = self.chosen_media();
        let name = |id: MediaId| {
            self.media_item(id)
                .map_or_else(String::new, |m| m.name.clone())
        };
        let used: Vec<(String, usize)> = chosen
            .iter()
            .map(|id| (name(*id), uses(&self.project, *id)))
            .filter(|(_, n)| *n > 0)
            .collect();
        let what = match chosen.as_slice() {
            [] => {
                self.show_message("Select a clip in the media browser first", true, cx);
                return;
            }
            [one] => name(*one),
            many => format!("{} clips", many.len()),
        };
        if !used.is_empty() {
            self.show_message(in_use_text(&used), true, cx);
            return;
        }
        self.commit_title_draft(cx);
        match self.project.remove_media("Remove from project", &chosen) {
            Ok(false) => {}
            Ok(true) => {
                self.after_project_change(cx);
                self.sources_changed(&chosen, cx);
                let done = format!("Removed {what} from the project. No files were deleted");
                self.show_notice(Notice::info(done).with_action("Undo", Workspace::undo), cx);
            }
            Err(e) => self.show_message(format!("Not removed: {e}"), true, cx),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{SampleClip, TempDir, importer, write_clip};

    #[test]
    fn files_that_changed_are_read_again_and_others_left_alone() {
        let dir = TempDir::new("watched");
        let (a, proxy) = (dir.path().join("a.mov"), dir.path().join("proxy.mov"));
        let one = SampleClip {
            frames: 2,
            ..SampleClip::default()
        };
        write_clip(&a, &one);
        write_clip(&proxy, &one);
        let file = importer().relink_clip(&a).unwrap().original;
        let stamp = FileStamp::read(&proxy).unwrap();
        let watched = |seen| Watched {
            media: MediaId(1),
            path: a.clone(),
            seen,
        };
        let used = || {
            watched(Seen::Used {
                original: file.stamp,
                proxy: Some((proxy.clone(), stamp)),
            })
        };
        assert!(!used().is_stale());
        std::fs::remove_file(&proxy).unwrap();
        assert!(used().is_stale(), "its proxy is gone");

        // Another file in its place: used before, not now, and not until it is back.
        let known = || watched(Seen::Other(file.identity().cloned()));
        assert!(known().is_stale(), "the right file is there");
        write_clip(&a, &SampleClip { frames: 4, ..one });
        let alone = watched(Seen::Used {
            original: file.stamp,
            proxy: None,
        });
        assert!(alone.is_stale());
        assert!(!known().is_stale(), "known to be another one");
        assert!(watched(Seen::Missing).is_stale(), "something is there");
        std::fs::remove_file(&a).unwrap();
        assert!(alone.is_stale() && !watched(Seen::Missing).is_stale());
    }

    #[test]
    fn clips_in_use_are_named() {
        let mut p = crate::demo::demo().project;
        let music = p.media().last().unwrap().id();
        assert_eq!(uses(&p, music), 1);
        let new = p.add_media("new.mov");
        assert_eq!(uses(&p, new), 0);
        let one = in_use_text(&[("Coast".into(), 2)]);
        assert!(one.starts_with("Coast can't be removed: 2 clips on the timeline use it."));
        let two = in_use_text(&[("Coast".into(), 2), ("Music".into(), 1)]);
        assert!(two.starts_with("2 of the selected files"));
    }
}
