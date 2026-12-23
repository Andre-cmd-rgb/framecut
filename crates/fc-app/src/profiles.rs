//! Input profiles: how Framecut reads each clip's colors, said in plain words, and the dialog
//! that chooses one for one or several clips.
//!
//! The catalog diagnoses every source ([`fc_catalog::ProfileDiagnosis`]): known, only assumed,
//! or not convertible (HDR, an unknown wide gamut). Assumed and unsupported colors are flagged
//! on the clip and before an export, never converted silently. The user's choice is saved with
//! the project and is one undo step however many clips it is for.

use fc_catalog::{
    AssumedBasis, CatalogEntry, KnownBasis, ProfileDiagnosis, SavedSource, UnsupportedColor,
};
use fc_color::{ProfileRegistry, UnhandledTransfer};
use fc_core::MediaId;
use fc_timeline::MediaRef;
use gpui::{Context, Window};

use crate::media::ColorNote;
use crate::media_bin::MediaDialog;
use crate::workspace::{Page, Workspace};

/// A profile's name, or its id when it is not installed.
fn name_of(id: &str, profiles: &ProfileRegistry) -> String {
    profiles
        .get(id)
        .map_or_else(|| id.to_string(), |p| p.name.clone())
}

/// What people call the primaries a file is tagged with.
fn gamut_name(tag: &str) -> &str {
    match tag {
        "bt2020" => "BT.2020",
        "smpte431" => "DCI-P3",
        "smpte432" => "Display P3",
        other => other,
    }
}

/// What the user should know about a source's colors; `None` when they are known.
pub fn color_note(diagnosis: &ProfileDiagnosis, profiles: &ProfileRegistry) -> Option<ColorNote> {
    match diagnosis {
        ProfileDiagnosis::Known { .. } | ProfileDiagnosis::NotVideo => None,
        ProfileDiagnosis::Assumed { profile, basis } => {
            let name = name_of(profile, profiles);
            let (known, why) = match basis {
                AssumedBasis::WeakMatch { rule, .. } => (
                    "The file doesn't fully say how its colors were recorded",
                    match rule.trim_end_matches('.') {
                        "" => String::new(),
                        rule => format!(" ({rule})"),
                    },
                ),
                // It may say a lot, such as BT.601 or sRGB.
                AssumedBasis::NoMatch => (
                    "No input profile here is made for what the file says about its colors",
                    String::new(),
                ),
            };
            Some(ColorNote {
                unsupported: false,
                label: "Color assumed",
                text: format!(
                    "{known}, so Framecut reads them as {name}{why}. Choose its input profile \
                     to be sure."
                ),
            })
        }
        ProfileDiagnosis::Unsupported { problem, chosen } => {
            let (label, what) = match problem {
                UnsupportedColor::Hdr(t) => (
                    "HDR",
                    format!(
                        "It is HDR ({}), which Framecut can't convert yet.",
                        match t {
                            UnhandledTransfer::Pq => "PQ",
                            UnhandledTransfer::Hlg => "HLG",
                        }
                    ),
                ),
                UnsupportedColor::WideGamut { primaries } => (
                    "Wide gamut",
                    format!(
                        "Its colors are {}, and no profile here reads them.",
                        gamut_name(primaries)
                    ),
                ),
                UnsupportedColor::MissingProfile(id) => (
                    "Profile missing",
                    format!("Its input profile {id} isn't installed here."),
                ),
            };
            let then = match chosen {
                Some(c) => format!("It is read as {}, as you chose.", name_of(c, profiles)),
                None => "Its colors are wrong in the preview, and it can't be exported until you \
                         choose an input profile."
                    .to_string(),
            };
            Some(ColorNote {
                unsupported: true,
                label,
                text: format!("{what} {then}"),
            })
        }
    }
}

/// What a clip's colors are read as when the user leaves the choice to Framecut.
pub fn automatic_text(entry: &CatalogEntry, profiles: &ProfileRegistry) -> String {
    let mut own = entry.clone();
    own.overrides.input_profile = None;
    match own.profile_diagnosis(profiles) {
        ProfileDiagnosis::Known { profile, basis } => {
            let name = name_of(&profile, profiles);
            match basis {
                KnownBasis::Recognized { .. } => format!("{name}, recognized from the file"),
                KnownBasis::UserChoice => name,
            }
        }
        ProfileDiagnosis::Assumed { profile, .. } => {
            format!("{}, a guess", name_of(&profile, profiles))
        }
        ProfileDiagnosis::Unsupported { problem, .. } => match problem {
            UnsupportedColor::Hdr(_) => "HDR: no profile fits, export stops".to_string(),
            UnsupportedColor::WideGamut { .. } => {
                "Wide gamut: no profile fits, export stops".to_string()
            }
            UnsupportedColor::MissingProfile(id) => format!("{id}, not installed here"),
        },
        ProfileDiagnosis::NotVideo => "No picture".to_string(),
    }
}

/// One line of the dialog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileOption {
    /// `None` leaves it to Framecut.
    pub id: Option<String>,
    pub name: String,
    pub detail: String,
    /// What the clips use now (all of them).
    pub current: bool,
}

/// The "Input profile" dialog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileDialog {
    pub media: Vec<MediaId>,
    /// Whose colors they are: a clip's name, or how many clips.
    pub subject: String,
    /// What is uncertain about them, if anything.
    pub note: Option<String>,
    pub options: Vec<ProfileOption>,
    pub selected: usize,
}

impl ProfileDialog {
    /// For `entries`, which have a picture; `None` without any.
    pub fn new(
        entries: &[&CatalogEntry],
        subject: String,
        profiles: &ProfileRegistry,
    ) -> Option<ProfileDialog> {
        let first = entries.first()?;
        let choice = first.overrides.input_profile.clone();
        let same = entries.iter().all(|e| e.overrides.input_profile == choice);
        let is = |id: Option<&str>| same && choice.as_deref() == id;
        let automatic = match entries {
            [one] => automatic_text(one, profiles),
            _ => "What each file says about itself".to_string(),
        };
        let mut options = vec![ProfileOption {
            id: None,
            name: "Automatic".to_string(),
            detail: automatic,
            current: is(None),
        }];
        options.extend(profiles.profiles().map(|p| {
            let p = &p.profile;
            ProfileOption {
                id: Some(p.id.clone()),
                name: p.name.clone(),
                detail: p.description.clone(),
                current: is(Some(&p.id)),
            }
        }));
        let note = match entries {
            [one] => color_note(&one.profile_diagnosis(profiles), profiles).map(|n| n.text),
            _ => None,
        };
        Some(ProfileDialog {
            media: entries.iter().map(|e| e.id).collect(),
            subject,
            note,
            selected: options.iter().position(|o| o.current).unwrap_or(0),
            options,
        })
    }

    pub fn move_selection(&mut self, forward: bool) {
        let last = self.options.len().saturating_sub(1);
        self.selected = if forward {
            (self.selected + 1).min(last)
        } else {
            self.selected.saturating_sub(1)
        };
    }
}

/// `media` with the input profile `choice` (`None`: automatic), ready for
/// `Project::update_media`.
pub fn with_profile(media: &MediaRef, choice: Option<&str>) -> MediaRef {
    let mut m = media.clone();
    let mut saved = SavedSource::from_metadata(&m.metadata);
    saved.overrides.input_profile = choice.map(str::to_string);
    saved.write_metadata(&mut m.metadata);
    m
}

impl Workspace {
    /// The clips the input profile command is about: on the Color page the graded clip's
    /// source, else the clips selected in the media browser. Only those with a picture.
    fn profile_targets(&self) -> Vec<MediaId> {
        let media = match self.page {
            Page::Color => self
                .grade_target()
                .and_then(|id| self.sequence().clip(id))
                .map(|c| vec![c.media])
                .unwrap_or_default(),
            _ => self.chosen_media(),
        };
        media
            .into_iter()
            .filter(|id| self.has_profile(*id))
            .collect()
    }

    /// Whether `media` has a picture, whose colors the user can say how to read.
    pub fn has_profile(&self, media: MediaId) -> bool {
        let entry = self.library.catalog.get(media);
        entry.is_some_and(|e| e.video().is_some())
    }

    /// Opens the input profile dialog for the selected clips.
    pub fn choose_input_profile(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let media = self.profile_targets();
        self.choose_profile_for(media, window, cx);
    }

    /// Opens the input profile dialog for `media`.
    pub fn choose_profile_for(
        &mut self,
        media: Vec<MediaId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let entries: Vec<&CatalogEntry> = media
            .iter()
            .filter_map(|id| self.library.catalog.get(*id))
            .collect();
        let subject = match media.as_slice() {
            [one] => self
                .media_item(*one)
                .map_or_else(String::new, |m| m.name.clone()),
            many => format!("{} clips", many.len()),
        };
        match ProfileDialog::new(&entries, subject, self.library.profiles()) {
            Some(dialog) => self.open_media_dialog(MediaDialog::Profile(dialog), window, cx),
            None => self.show_message(
                "Select a clip with a picture in the media browser first",
                true,
                cx,
            ),
        }
    }

    /// Reads the dialog's clips with the option chosen in it, as one undo step.
    pub fn apply_input_profile(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(MediaDialog::Profile(dialog)) = self.bin.dialog.take() else {
            return;
        };
        window.focus(&self.editor_focus, cx);
        cx.notify();
        let Some(option) = dialog.options.get(dialog.selected) else {
            return;
        };
        self.commit_title_draft(cx);
        let refs: Vec<MediaRef> = dialog
            .media
            .iter()
            .filter_map(|id| self.project.media_ref(*id))
            .map(|m| with_profile(m, option.id.as_deref()))
            .collect();
        match self.project.update_media("Choose input profile", refs) {
            Ok(false) => {}
            Ok(true) => {
                self.sources_changed(&dialog.media, cx);
                let text = match &option.id {
                    Some(_) => format!("{} is read as {}", dialog.subject, option.name),
                    None => format!("{}: input profile automatic", dialog.subject),
                };
                self.show_message(text, false, cx);
            }
            Err(e) => self.show_message(format!("Input profile not changed: {e}"), true, cx),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{SampleClip, TempDir, importer, profiles, write_clip};
    use fc_catalog::{Catalog, ExportGate};
    use fc_timeline::Project;

    #[test]
    fn notes_say_what_is_uncertain_and_what_to_do() {
        let profiles = profiles();
        let known = ProfileDiagnosis::Known {
            profile: "apple-log".into(),
            basis: KnownBasis::UserChoice,
        };
        assert_eq!(color_note(&known, &profiles), None);
        let assumed = ProfileDiagnosis::Assumed {
            profile: "rec709".into(),
            basis: AssumedBasis::NoMatch,
        };
        let note = color_note(&assumed, &profiles).unwrap();
        assert!(!note.unsupported);
        assert!(
            !note.text.contains("rec709"),
            "names, not ids: {}",
            note.text
        );
        // The file may say a lot that no profile is for; it isn't said to be silent.
        assert!(!note.text.contains("doesn't"), "{}", note.text);
        let gamut = ProfileDiagnosis::Unsupported {
            problem: UnsupportedColor::WideGamut {
                primaries: "smpte432".into(),
            },
            chosen: None,
        };
        let note = color_note(&gamut, &profiles).unwrap();
        assert!(note.text.contains("Display P3"), "{}", note.text);
        let hdr = |chosen: Option<&str>| ProfileDiagnosis::Unsupported {
            problem: UnsupportedColor::Hdr(UnhandledTransfer::Hlg),
            chosen: chosen.map(str::to_string),
        };
        let note = color_note(&hdr(None), &profiles).unwrap();
        assert!(note.unsupported && note.label == "HDR");
        assert!(note.text.contains("can't be exported"), "{}", note.text);
        let note = color_note(&hdr(Some("apple-log")), &profiles).unwrap();
        assert!(note.text.contains("as you chose"), "{}", note.text);
    }

    /// A choice goes into the project (so it is saved and can be undone), and turns a source
    /// an export refuses into one it only warns about.
    #[test]
    fn a_choice_is_kept_by_the_project_and_undone_as_one_step() {
        let dir = TempDir::new("profile-choice");
        let mut project = Project::new();
        let mut catalog = Catalog::new();
        let mut ids = Vec::new();
        for (name, hlg) in [("plain.mov", false), ("hlg.mov", true)] {
            let path = dir.path().join(name);
            let clip = SampleClip {
                frames: 2,
                sound: false,
                hlg,
                ..SampleClip::default()
            };
            write_clip(&path, &clip);
            let clip = importer().import_clip(&path, None).unwrap();
            let id = project.add_media(clip.path());
            catalog.insert(id, clip).unwrap();
            ids.push(id);
        }
        let profiles = profiles();
        let hdr = catalog.get(ids[1]).unwrap();
        assert_eq!(
            hdr.profile_diagnosis(&profiles).export_gate(),
            ExportGate::Block
        );
        assert!(automatic_text(hdr, &profiles).starts_with("HDR"));

        let entries: Vec<_> = ids.iter().filter_map(|id| catalog.get(*id)).collect();
        let dialog = ProfileDialog::new(&entries, "2 clips".into(), &profiles).unwrap();
        assert!(dialog.options[0].current && dialog.options[0].id.is_none());
        assert_eq!(dialog.options.len(), profiles.profiles().count() + 1);

        let refs = ids
            .iter()
            .map(|id| with_profile(project.media_ref(*id).unwrap(), Some("apple-log")))
            .collect();
        assert!(project.update_media("Choose input profile", refs).unwrap());
        let saved = Project::from_json(&project.to_json().unwrap()).unwrap();
        for id in &ids {
            let kept = SavedSource::from_metadata(&saved.media_ref(*id).unwrap().metadata);
            assert_eq!(kept.overrides.input_profile.as_deref(), Some("apple-log"));
            *catalog.overrides_mut(*id).unwrap() = kept.overrides;
        }
        let gate = |i: usize| {
            catalog
                .get(ids[i])
                .unwrap()
                .profile_diagnosis(&profiles)
                .export_gate()
        };
        assert_eq!((gate(0), gate(1)), (ExportGate::Allow, ExportGate::Warn));
        assert!(project.undo());
        assert!(ids.iter().all(|id| {
            SavedSource::from_metadata(&project.media_ref(*id).unwrap().metadata)
                == SavedSource::default()
        }));
    }
}
