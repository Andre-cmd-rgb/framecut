# Editing UI: interaction and visual spec

The next round of app work for `fc-app`: transitions, titles, levels and fades, waveforms, trimming, transport, track headers, Deliver and recovery. Each section gives interactions, states, layout, exact copy, the APIs it calls and a priority. The build order is at the end.

Written against the code on 2026-12-17. Function and type names are real unless marked **missing**.

## 0. Ground rules and shared pieces

### 0.1 Rules every feature follows

1. **Keyboard first.** Every action is a row in the `commands!` table in `crates/fc-app/src/commands.rs`, so it is in the palette and its tooltip shows the key. Section 10 lists all new commands.
2. **Nothing moves while idle.** No blinking caret, no spinner, no pulsing. One-shot timers (a notice that clears itself) are fine. Progress redraws only while work runs, and at most 2 times a second.
3. **GPUI can't draw over the picture.** The viewer is a native child window that covers GPUI (tooltips over it are already hidden, see `TODO.md`). So every readout goes in the chrome around the picture: the viewer header (32 px), the transport (40 px) or the status bar (26 px). Guides and two-up pictures are drawn by the renderer and need new engine calls (named where used). A popup that would overlap the video hides the surface while it is open, as the palette does today with `SurfaceLink::set_visible(false)`.
4. **One gesture, one undo step.** A drag previews, then applies one `Edit` on release (the pattern in `ui/timeline.rs` and `grading.rs`). A typing session in one field is one step.
5. **Never silent.** A refused or adjusted edit says what happened and why in the status bar, in plain words, with an `Undo` action when something was changed.
6. **No modals** except the two that guard data loss: unsaved changes (exists) and quitting with exports in the queue (section 7).

### 0.2 Existing measurements to reuse

| Name | Value | Where |
|---|---|---|
| `TOP_BAR` / `HEADER` / `STATUS_BAR` | 40 / 32 / 26 px | `ui/mod.rs` |
| `RULER_H` | 26 px | `ui/timeline.rs` |
| `VIDEO_ROW` / `AUDIO_ROW` | 44 / 34 px, grow up to ×1.8 (79 / 61) | `ui/timeline.rs` |
| Clip box | top 3 px, height `row − 6`, radius 3, label strip `LABEL_H` 16 px | `ui/timeline.rs` |
| Track header width | 164 px, 116 to 260 (section 6) | `Layout::track_header_width` in `settings.rs` |
| `EDGE_GRAB` / `SNAP_PX` / `DRAG_START_PX` | 6 / 8 / 3 px | `ui/timeline.rs` |
| Icon button / small button | 26 × 26, icon 15 / h 26, text 12 | `ui/mod.rs` |
| Inspector row / slider row | 24 / 28 px; label 82 px; value box 52 × 20 | `ui/inspector.rs` |
| Type scale | 13 / 12 / 11 / 10 px (`TEXT`, `TEXT_SMALL`, `TEXT_XS`, `TEXT_TINY`) | `ui/mod.rs` |
| Side padding | 12 px (`px_3`) in panels | everywhere |

Time values in copy are `seconds:frames` (`1:00`, `0:12`) below one minute and timecode above, in the mono font.

### 0.3 Shared pieces to build first

These are used by several features. All are app-side unless marked.

**A. `TimelineSelection`** replaces `Workspace::selection: Vec<ClipId>`:

```rust
enum TimelineSelection {
    None,
    Clips(Vec<ClipId>),
    Transition(TransitionId),
    /// A cut, named by its outgoing clip (as `Edit::Roll` and `Edit::AddTransition` name it).
    EditPoint { clip: ClipId, side: EditSide },   // EditSide::{Out, In, Both}
}
```

A free clip edge (no neighbor) is `EditPoint` with `Out` or `In` only. `Deselect` (Esc) clears it. `after_project_change` drops IDs that no longer exist.

**B. Notice** replaces `Workspace::message: Option<(SharedString, bool)>`:

```rust
struct Notice { text: SharedString, kind: NoticeKind /* Info, Error */, action: Option<(&'static str, Run)> }
```

Shown where the message is today (status bar middle). An action is a text button (`ui::button`, accent text) right after the text. Info clears after 5 s, errors and notices with an action after 10 s, or on the next edit. Same single timer as `show_message`.

```
│ ⏻ Plugged in  Proxy 1920×1080 · GPU decode   Move: removed 1 transition whose clips no longer meet  [Undo]      24 fps  48 kHz │
```

**C. Edit preview.** Drags need "what would this edit do" before release: the resulting sequence (to show in the viewer), `Created::removed_transitions` (to dim them) and the exact `EditError` (to stop at limits). **Missing:** `Project::preview(&self, sequence: usize, edit: &Edit) -> Result<(Sequence, Created), EditError>`, a thin public wrapper over `edit::apply_checked` that records nothing. Until it exists: `let mut p = self.project.clone(); p.apply(seq, edit)` and read `p.sequence(seq)` (tracks are shared copy-on-write, so the clone is cheap). Call it only when the frame-snapped delta changes, never on every mouse move.

**D. `TextInput`.** One view implementing GPUI's `EntityInputHandler`, so IME works (titles support Arabic), for every text field, the palette's included. Single- or multi-line, selection, clipboard, its own undo and redo (never the project's), `Enter` commits, `Esc` reverts, blur commits. Height 22 px per line, `theme.sunken` fill, 1 px `border_soft`, radius 3, 6 px horizontal padding, 12 px text; focused: 1 px `accent` border. The caret is a steady 1 px `text` line. It does not blink. Its key context is `TextInput`, which `Editor` bindings don't reach, so typing never edits the timeline.

**E. `ValueField`.** The inspector's value box made editable: drag left/right to scrub (1 step per 2 px, Shift ×0.1), double-click to type (it becomes a `TextInput`). `Tab` reaches it: `↑`/`↓` step (Shift ×0.1), `Enter` types, and presses less than a second apart are one undo step, as long as they are on the same clips and nothing else (an edit, a save, an import) comes in between. `Delete` does nothing there. Shows `accent_text` when not at its default; double-click on the row label resets. A scrub is one undo step, applied on release.

**F. `Menu`.** A small popover for right-click: rows 26 px, 12 px text, shortcut keycap on the right, radius 6, `theme.bar` fill, 1 px `border`, `shadow_md`, width 220 px. `↑`/`↓`/`Enter`/`Esc`. Every row runs a command from the table (a menu is never the only way to reach an action). Position: below-right of the click, flipped to stay in the window; rule 3 if it overlaps the video.

**G. `edit_error_text(&EditError, &Workspace) -> String`.** `apply_edit` shows `format!("{label}: {e}")` today, which prints IDs (`clip#12`). Replace with this copy (clip and track names from `clip_name` and `track_label`):

| `EditError` | Copy |
|---|---|
| `TrackLocked(t)` | `{V1} is locked. Unlock it to edit its clips.` |
| `TrackLocked(t)` when the named clip's own track is not `t` | `{A1} is locked, so the linked sound can't follow. Unlock {A1}, or turn off linked selection ({Ctrl+Shift+L}).` |
| `Overlap { .. }` | `No room: {first} and {second} would overlap on {V1}.` |
| `OutsideMedia { .. }` | `{clip} has no more frames on that side.` |
| `NotAdjacent(c)` | `No clip starts where {clip} ends, so there is no cut to change.` |
| `NotEnoughHandles { clip, edge, needed, available, .. }` | `{clip} has {available} of spare frames {before its in point / after its out point}; the transition needs {needed}.` |
| `TransitionDoesNotFit { clip, .. }` | `{clip} is too short for its transitions.` |
| `TransitionExists(_)` | `That cut already has a transition.` |
| `InvalidFade { clip }` | `The fades of {clip} can't be longer than the clip.` |
| `EmptyClip` | `A clip must keep at least one frame.` |
| anything else | `{label}: {e}` as today |

**H. Theme tokens to add** (`theme.rs`), dark / light:

| Token | Dark | Light | Use |
|---|---|---|---|
| `clip_title` | `0x4d4468` | `0xb9aed9` | title and solid-color clips |
| `clip_title_selected` | `0x655a8a` | `0x9f91cc` | selected |
| `overlay_line` | `clip_text` at 0.45 | same | transition chips, fade ramps, gain badge borders |

Nothing else needs a new color: selection is `accent`, limits are `error`.

**I. Icons to add** (`icons.rs`, same 15 px line style): `Pointer`, `Trim`, `Transition`, `TitleT`, `Plus`, `More`, `FolderOpen`, `Warning`.

---

## 1. Transitions on the timeline — **must**

Model: `Edit::AddTransition`, `Edit::SetTransition`, `Edit::RemoveTransition`, `TransitionSpec`, `TransitionKind::{CrossDissolve, DipToBlack, DipToWhite}`, `Alignment::{Center, StartAtCut, EndAtCut}`, `Track::transitions()`, `Track::transition_span()`, `Track::transition_from()/transition_to()`, `Created::transitions`, `Created::removed_transitions`, `Project::dropped_transitions()`.

Defaults: cross-dissolve, 1 s, centered. `with_linked` is always `self.tl.linked`, so a picture dissolve crossfades its linked sound.

### 1.1 Adding

| How | Behavior |
|---|---|
| `Ctrl+T` ("Transition: add cross-dissolve") | Targets, first that applies: the selected edit point; every cut between adjacent selected clips (one `Edit::Batch`); the cut nearest the playhead on the focus track (section 6) within 1 s. No target: notice `Select a cut or put the playhead near one to add a transition.` |
| Palette | `Transition: add dip to black`, `Transition: add dip to white`, same targeting. No default keys. |
| Right-click a cut | `Menu`: `Add cross-dissolve  Ctrl+T` · `Add dip to black` · `Add dip to white` · separator · `Select edit point  V`. On a cut that has one: `Remove transition  Del` · `Centered on cut` · `Ends at cut` · `Starts at cut` (the current one checked). |
| Drag from the Toolbox (1.6) | The cut nearest the pointer on the track under it, within 12 px, shows a drop mark: a 3 px `accent` bar the height of the clip, with the transition drawn as the drop would leave it (shortened or moved to one side where 1.2 says so, with its reason in the status bar). Drop adds it there, by the rules of `Ctrl+T`. Where it can't go (1.2 step 4, a locked track, the cut has one already) the bar is `error` and the status bar says why, before and after the drop. A drop on the tracks but off a cut adds nothing: `Drop a transition on a cut between two clips.` |

After adding, the new transition is selected (`TimelineSelection::Transition(created.transitions[0])`) and the inspector shows it (1.4).

### 1.2 When handles are too short

iPhone clips appended whole have no handles, so this is the common case, not an edge case. The add command tries in order and **always says what it did**:

1. Full duration, centered. Fits: add it. No notice.
2. `NotEnoughHandles` on one or both sides: shorten to the longest centered duration that fits, if that is at least 2 frames. `available` in the error gives the limit per side; duration = 2 × the smaller side, rounded down to an even frame count. Notice (info, `Undo`): `Cross-dissolve shortened to {0:10}: {clip} has only {0:05} of spare frames {before its in point}.`
3. One side has no handle at all: use the alignment that needs only the other side (`StartAtCut` plays the outgoing clip past its out point; `EndAtCut` starts the incoming clip early), full duration or as long as fits. Notice (info, `Undo`): `Cross-dissolve starts at the cut: {incoming clip} has no spare frames before its in point.` (or `ends at the cut: {outgoing clip} has no spare frames after its out point.`)
4. Neither side has a handle: nothing is added. Notice (error): `Can't add a transition here: both clips are used to their first and last frame. Trim either one to leave spare frames.` The cut draws a 2 px `error` line the height of the clip until the notice clears.
5. `TrackLocked` from a linked track: copy from 0.3 G.

Implementation: each attempt is an `Edit::AddTransition` run through preview (0.3 C); apply the first that passes. At most four previews.

### 1.3 On the cut

A transition is a chip across the bottom of its two clips, over `Track::transition_span(tr)`. The clip names stay readable above it.

```
 video row 44 px (clip 38 px)                          audio row 34 px (clip 28 px)
┌─────────────────────────┐┌──────────────────────┐   ┌───────────────────┐┌─────────────────┐
│ A001…C075               ││ A001…C076            │   │ A001…C075         ││ A001…C076       │ 16 label
│                 ┌───────┼┼───────┐              │   │           ╔═══════╪╪═══════╗         │
│                 │ Dissolve 1:00 ╱│              │   │           ║      ╳        ║         │ 10 chip
└─────────────────┴───────┴┴───────┴──────────────┘   └───────────╩═══════╧╧═══════╩─────────┘
                  ◄ before cut ► ◄ after ►
```

- Chip height: 14 px on video rows, 10 px on audio rows, flush with the clip's bottom edge, 1 px inside it. Left and right from `scale.x_of(span.start)` and `x_of(span.end)`, whole pixels.
- Fill `clip_text` at 0.16, 1 px border `overlay_line`, radius 2. A 1 px vertical line at the cut, `clip_text` at 0.6.
- Glyph, painted in a `canvas`, 1 px `clip_text` at 0.8: cross-dissolve is one diagonal from bottom-left to top-right; dip to black is a `V` whose point sits at the turn (`TransitionLayer::turn` position); dip to white is a `Λ`. On audio rows every kind draws an `╳` (crossfade) or `V` (dip, fade through silence).
- Label inside the chip when it is at least 64 px wide (video rows only): `Dissolve 1:00`, `Dip black 1:00`, `Dip white 1:00`, 10 px, `clip_text`. A kind this build doesn't know (`TransitionKind::Other`) reads `Transition 1:00`.
- Narrower than 9 px (zoomed out): a 3 px wide tick at the cut, chip height, `clip_text` at 0.6. One less than 2 px from the tick before it is left out, unless it is selected or would be removed.

| State | Look |
|---|---|
| Normal | as above |
| Hover | border `clip_text` at 0.8; cursor `PointingHand`; ends show `ResizeLeftRight` in their 4 px grab zones |
| Selected | fill `accent_soft`, border `accent`, glyph `accent` |
| Dragging an end | selected look; a duration readout chip above the dragged end (`1:04`, mono 10 px on `theme.bar`, radius 3) |
| At a limit | the dragged end gets a 2 px `error` cap; status bar shows the reason from 0.3 G while the pointer is held past the limit |
| Would be removed (during another drag) | whole chip at 0.3 opacity with a 1 px `error` border |
| Track locked | under the lane's `track_off` veil, no hover or drag |

### 1.4 Changing duration and alignment

**Mouse.** Click selects. Drag an end to change the duration, snapped to frames:

- `Center`: both ends move symmetrically; the duration changes 2 frames per frame of drag, so each side stays on whole frames.
- `StartAtCut`: only the right end moves. `EndAtCut`: only the left end.
- The drag stops at the longest duration that previews without an error. Release applies one `Edit::SetTransition { transition, spec, with_linked }`.
- Double-click the chip: focuses the Duration field in the inspector.
- `Delete` or `Backspace` with a transition selected: `Edit::RemoveTransition` (the existing `DeleteSelection` command branches on the selection).

**Keyboard.** With a transition selected: `,` / `.` shorten or lengthen by 2 frames (1 frame when not centered), `Shift+,` / `Shift+.` by 10 frames. Palette: `Transition: center on cut`, `Transition: end at cut`, `Transition: start at cut`, `Transition: remove`. Changing alignment keeps the duration; if it no longer fits, shorten as in 1.2 step 2 and say so.

**Inspector** (Cut tab, when a transition is selected; header note is the kind's name):

```
┌ Inspector  Cross-dissolve ────────────────────┐
│ [ Cut ][ Color ][ Audio ][ Title ]            │
│ TRANSITION                                    │
│ ◉ Cross-dissolve                              │  radio rows, 24 px
│ ○ Dip to black                                │
│ ○ Dip to white                                │
│ Duration                             [ 1:00 ] │  ValueField, step 1 frame
│ POSITION                                      │
│ ○ Ends at cut                                 │
│ ◉ Centered on cut                             │
│ ○ Starts at cut                               │
│ SPARE FRAMES                                  │
│ A001…C075 after its out point   0:18 of 0:12  │  row; value in `error` when short
│ A001…C076 before its in point   0:12 of 0:12  │
│ [ Remove transition ]                         │  ui::button
└───────────────────────────────────────────────┘
```

"Spare frames" rows read `available of needed`. Available comes from the clip and its media: `(media.duration − clip.source_out()) / speed` after the out point, `clip.source_in / speed` before the in point, `∞` shown as `—` for generator clips. A radio row that would not fit is still clickable; choosing it shortens as in 1.2 and says so.

### 1.5 When an edit removes transitions

`Created::removed_transitions` is non-empty for an edit that was not `RemoveTransition` or `RemoveTrack`:

- **During the drag** (move, trim): preview the edit each time the delta changes; the chips named in `removed_transitions` draw in the "would be removed" state. The user sees it before releasing.
- **After**: notice (info, `Undo`): `{Edit::label()}: removed 1 transition whose clips no longer meet.` Plural: `removed {n} transitions whose clips no longer meet.` `Undo` runs the `Undo` command.
- **On open**, when `Project::dropped_transitions()` is non-empty: notice (info, 10 s): `{n} transitions no longer fit their clips and were left out. Save to keep the project this way.` Mark the file dirty (`ProjectFile::changed()`), as the method's doc asks.

To move a cut and keep its transition, the user rolls it (section 4). The notice does not teach this; the roll zone's tooltip does.

### 1.6 Toolbox list

The media browser header on the Edit page gains a `segmented` control: `[ Media | Toolbox ]` (replacing the `Media` title; the clip count and the import buttons show only on Media). In a panel narrower than 210 px its two halves are icons, as the import buttons need the room, and the rows leave their key to the tooltip. It opens on Media, is not saved, and an import goes back to Media. Toolbox is a static list, 28 px rows, 12 px text, a 14 px icon, grouped under 11 px section titles:

```
┌ [ Media | Toolbox ] ───────────┐
│ TRANSITIONS                    │
│  ╱  Cross-dissolve      Ctrl+T │
│  V  Dip to black               │
│  Λ  Dip to white               │
│ TITLES                         │
│  T  Title                      │
│  T  Lower third                │
│  T  Place and date             │
│ GENERATORS                     │
│  ■  Solid color                │
└────────────────────────────────┘
```

Rows are focusable (`↑`/`↓`, `Home`/`End`; the list is one stop for `Tab`), `Enter` or double-click runs the row's command with the keyboard targeting rules, and rows drag onto the timeline. Hover: `theme.hover`. Tooltip: the command label and key. A line under the rows says so: `Drag onto the timeline, or double-click to add at the playhead.` No thumbnails, no search: seven rows. `Show toolbox` opens it with the keyboard on the list.

**Dragging a row.** The lanes show what a drop would do, through the same preview as every drag (0.3 C), and a drop is one undo step. Until the pointer is over a place that takes it, a label next to it (`theme.bar`, icon, name, and `Drop on a cut` or `Drop on a video track`) says what is held; the pointer itself shows whether a drop there does something. `Esc` cancels, as do another page, the palette, a menu or a dialog a key opens and another window that takes the keyboard; a drop outside the timeline does nothing, and the wheel still scrolls and zooms the timeline. Built in `ui/timeline/tool_drag.rs`.

---

## 2. Title editor — **must** (core), **should** (style extras)

Model: `Edit::PlaceGenerator { tracks, placement, generator, duration }`, `Edit::SetGenerator { clip, generator }`, `Generator::title(fc_titles::FORMAT_VERSION, spec.to_value())`, `TitleSpec::from_value(clip.generator.params)`, `Generator::solid_color(rgb)`, `Clip::is_generator()`, `fc_titles::{Template, TitleLine, Align, Color, SafeArea, Backing, Shadow, layout, safe_rect, render, TitleCache}`.

The viewer draws titles like every other layer, so it is the preview while one is edited.

### 2.1 Adding a title

Commands (palette and Toolbox rows): `Title: add title`, `Title: add lower third`, `Title: add place and date`, `Clip: add solid color`.

- **Where:** at the playhead, on the lowest video track above V1 that is empty over `[playhead, playhead + duration)`, shown and not locked. None: a new track on top.
- **Edit:** `Edit::PlaceGenerator { tracks: vec![track], placement: Placement::Overwrite(playhead), generator, duration }`, or `Edit::PlaceGeneratorOnNewTrack` when no track is free: one undo step either way. Duration 4 s for titles, 5 s for a solid color, snapped to frames.
- **Spec:** `TitleSpec::new(template, lines)` (it sets the template's backing or shadow and half-second fades). Starting lines: Title `["Title"]`; Lower third `["Name", "Role"]`; Place and date: filled from the clip underneath (2.5).
- **Then:** select the new clip, switch the inspector to the Title tab (open the inspector if closed), focus the first text field with all text selected. Typing replaces the placeholder at once.
- **Drag from the Toolbox:** dropping on a video lane places the clip with its start at the pointer on that track, over what is there (`Placement::Overwrite`). Its start or its end snaps like a dragged clip's (`Alt` flips snapping). While a title or a color is held, a 16 px strip stands between the ruler and the top video lane with `New video track` (10 px) in the header column; over it or the ruler it lights up `accent_soft` with the clip drawn at its time, and a drop adds a track on top. The tracks keep their height and move down by the strip. A locked track refuses it in the usual words; on an audio track: `Drop titles and colors on a video track.` The rest is as for the commands.
- **The playhead:** a title is seen while its text is typed. When it is new, or one of its text fields is clicked or tabbed into (`Enter` and a double click on the clip do that too), the viewer shows the timeline and playback pauses. Where the title doesn't show at the playhead (it is elsewhere, or on the first frames of its fade-in, as when it is added at the playhead), the playhead goes to its first frame at full strength. Selecting a title moves nothing. Undo leaves the playhead there.

### 2.2 On the timeline

- Color `clip_title` / `clip_title_selected`. No head thumbnail.
- Name (`Workspace::clip_name` must handle generators; today it prints the media ID): a title shows its first line's text, with line breaks as spaces; empty text shows the template name (`Title`, `Lower third`, `Place and date`). A solid color shows a 9 px swatch of its color (1 px `overlay_line` border) and `Color #1A1A1A`.
- A title has no length limit: its edges trim freely.
- `Enter` with a title clip selected focuses its first text field. Double-click does the same.

### 2.3 Inspector, Title tab

Shown when the first selected clip is a title. Otherwise the tab says `Select a title on the timeline, or add one:` followed by three `ui::button`s: `Title`, `Lower third`, `Place and date`.

```
┌ Inspector  Amina Haddad ──────────────────────┐
│ [ Cut ][ Color ][ Audio ][ Title ]            │
│ TEMPLATE                                      │
│ [ Title | Lower third | Place and date ]      │  segmented, full width
│ TEXT                                          │
│ Name   [ Amina Haddad              ] [  5.2 ] │  TextInput + size ValueField (52 px)
│ Role   [ Guide, Essaouira          ] [  3.1 ] │
│ STYLE                                         │
│ Color  ● ● ● ● ● ● ● ●           [ #FFFFFF ]  │  8 swatches 16 px, hex TextInput 72 px
│ Align  [ Auto | Left | Center | Right ]       │
│ Weight [ Auto | Regular | Medium | Bold ]     │  should
│ Box behind text                          [✓]  │
│ Shadow                                   [ ]  │
│ SAFE AREA                                     │
│ Margins              [ Title safe | Action safe ] │
│ Show guides in viewer                    [✓]  │
│ FADES                                         │
│ Fade in                              [ 0:12 ] │
│ Fade out                             [ 0:12 ] │
│ Curve  [ Linear | Smooth ]                    │  should
└───────────────────────────────────────────────┘
```

Field by field:

| Control | Reads and writes | Notes |
|---|---|---|
| Template | `spec.template` | Switching keeps text, color, sizes, align and fades. It sets `backing` and `shadow` to what `TitleSpec::new` gives the new template. A template this build doesn't know (`Template::Unknown`) shows no segment lit and the note `This title uses a template from a newer Framecut. It is drawn as a centered title.` |
| Text rows | `spec.lines[i].text` | Labels by template: Title → `Title`, `Subtitle`; Lower third → `Name`, `Role`; Place and date → `Place`, `Date`. `Enter` commits and moves to the next row; `Shift+Enter` adds a line break (`\n`, which the layout honors); `Esc` reverts. Row 2 is created on first input and removed when emptied. More than two lines in a loaded spec show as extra rows labeled `Line 3`… |
| Size | `spec.lines[i].size: Option<f32>` (fraction of frame height) | Shown as percent of frame height, one decimal. `None` shows the template's size (read from `fc_titles::layout(&spec, w, h).lines`, matching on `LayoutLine::source`) in `text_muted`; a set value in `accent_text`. Range 1.0–25.0, step 0.1. Double-click the row label: back to `None`. |
| Color | `spec.color` | Swatches: `#FFFFFF`, `#F4EFE6`, `#C9CCD1`, `#000000`, `#FFB12D`, `#E5484D`, `#6FB59E`, `#5B8DEF`. The current one has a 1 px `accent` ring 2 px out. Hex field parses with `Color::from_hex`; invalid text gets an `error` border and is not applied. A color picker is **later**. |
| Align | `spec.align: Option<Align>` | `Auto` is `None` (the template's side, mirrored for right-to-left text). |
| Weight | `lines[i].weight` for all lines | `Auto` is `None` (the template's weights); 400 / 500 / 700. Lines that differ light no segment. **should** |
| Box behind text | `spec.backing` | On: `Backing::default()`. Off: `None`. |
| Shadow | `spec.shadow` | On: `Shadow::default()`. Off: `None`. |
| Margins | `spec.safe_area` | `SafeArea::TITLE_SAFE` / `SafeArea::ACTION_SAFE`. The tooltips give the margins (5%, 3.5%). Other saved values light neither segment. |
| Fade in / out | `spec.fade_in`, `spec.fade_out` | Step 1 frame, 0 to clip length; the two together can't exceed the clip (clamp). See the rule below. |
| Curve | `spec.fade_curve` | `FadeCurve::Linear` / `Smooth`. **should** |

**One source for title fades.** A title has two places a fade could live: `TitleSpec::fade_in/out` and the clip's `Opacity` fades. The UI edits only the title's own (`SetGenerator`), on the inspector and on the clip's fade handles (3.2); it never sets `Opacity` fades on a title clip. The Opacity slider (3.1) still works on titles.

**Undo.** Each committed field is one `Edit::SetGenerator { clip, generator: Generator::title(FORMAT_VERSION, spec.to_value()) }`. While typing, the uncommitted spec is shown through the edit preview (0.3 C) loaded into the timeline transport (`Transport::load(Program::Timeline(preview))`), at most once per keystroke. Toggles, segments and swatches commit at once.

**Errors.** `TitleSpec::from_value` fails (`SpecError::NewerVersion`): the tab shows `This title was made by a newer Framecut and can't be edited here. It is kept as it is.` and no controls. Text beyond `fc_titles::MAX_TEXT_CHARS` (4000): the field stops accepting input and its border turns `error` with the tooltip `Titles show the first 4,000 characters.`

### 2.4 Safe-area guides in the viewer — **should**

Drawn by the renderer over the presented picture (rule 3), never into exports or anything read back. The app gives them to `VideoSurface::set_guides(Option<ViewerGuides>)` (`fc-app/src/safe_guides.rs`); `fc-render` turns them into rectangles of whole pixels, and `fc-gpu-d3d11` draws those as it presents. A change while paused draws the frame once more (the viewer calls its target-change listener). A gap has no guides, nor do two pictures side by side (4.3).

```rust
struct ViewerGuides { rects: Vec<GuideRect>, center_cross: bool, accent: [f32; 3], line: f32 }  // normalized 0..1; `line` in window pixels
struct GuideRect { x0: f32, y0: f32, x1: f32, y1: f32, style: GuideStyle }  // Outer, Inner, Selected
```

```
┌──────────────────────────────────────────────────┐
│ ┌──────────────────────────────────────────────┐ │  action safe 3.5%: 1 px white at 0.25
│ │ ┌──────────────────────────────────────────┐ │ │  title safe 5%: 1 px white at 0.4
│ │ │                    +                     │ │ │  center cross 16 px, white at 0.4
│ │ │ ┏━━━━━━━━━━━━━━━━━┓                      │ │ │  selected title's text box:
│ │ │ ┃ Amina Haddad    ┃                      │ │ │  1 px accent (TitleLayout::text)
│ │ │ ┗━━━━━━━━━━━━━━━━━┛                      │ │ │
│ │ └──────────────────────────────────────────┘ │ │
│ └──────────────────────────────────────────────┘ │
└──────────────────────────────────────────────────┘
```

Each white line has a 1 px black line at 0.25 on its outside so it reads on bright footage. Rectangles come from `SafeArea::ACTION_SAFE`, `SafeArea::TITLE_SAFE` and `fc_titles::layout(...)`. They cover what titles are laid out in: the whole picture area, not a letterboxed file in it. That has the shape of every export, 16:9, whatever the viewer's (`picture_rect` in `fc-app/src/viewer.rs`), so the margins are the export's too.

Shown when all hold: "Show guides in viewer" is on (default on; a view setting saved in `Settings`, not in the project), a title clip is selected, the playhead is inside it, and playback is paused. Hidden during playback. Command: `Viewer: show safe-area guides (on / off)`.

### 2.5 Place and date from clip metadata

The **source clip** is the file clip on the highest video track below the title at the title's start time: walk `Sequence::composite_at(title.timeline_start).layers` top down and take the first clip that is not a generator. Its catalog entry is `self.library.catalog.get(media)`.

**Date** (line 2): `CatalogEntry::recording_date()` (the user's override, else the detected day). Written as `10 June 2026` (day, English month name, year). No source clip or no date: the field is empty with the placeholder `Date` and the helper line `{clip} has no recording date.` When `RecordingDay::source` is `DaySource::UtcTag`, the helper line reads `From a UTC time stamp: the local day may differ.`

**Place** (line 1): place names can't be looked up offline, so coordinates are only offered, not filled in. Fill order:

1. The place text of another place-and-date title in this project whose source clip was recorded on the same day (the most recently edited one).
2. Otherwise empty, placeholder `Place`, focused for typing.

When the file carries coordinates, a helper line under the field reads `Recorded at 31.51° N, 9.76° W` with a small `Use` text button that writes exactly that text into the field, as one undo step; it stays until the place says that. They come from `CatalogEntry::location()`, which reads the ISO 6709 tag (`com.apple.quicktime.location.ISO6709` or `location`, written like `+31.5085-009.7595+012.000/`; also with minutes and seconds) in `SourceDescription::tags`. A tag that is not a legal position is ignored, and so is 0,0, which cameras write without a fix.

The fill happens once, when the title is added. The result is plain text: moving the title over another clip does not change it. A 20 px `Icon::Reset` button at the right of the TEXT section title (`Fill again from the clip underneath`) re-reads both lines as one undo step; it only overwrites a line that is empty or still equals what the last fill wrote.

---

## 3. Opacity, gain, fades and waveforms

Model: `Edit::SetOpacity { clip, opacity }`, `Edit::SetGain { clip, gain }`, `Clip::opacity()`, `Clip::gain()`, `Opacity { value, fade_in, fade_out }`, `Gain { db, fade_in, fade_out }`, `Gain::MAX_DB` (+24), `Gain::linear()`. Hearing gain and fades needs the mixer work in `TODO.md` ("Mixer: per-sample gain envelopes"); the controls and the saved values don't.

### 3.1 Inspector — **must**

**Cut tab**, a new section between Clip and Timeline for video clips (files, titles, colors):

```
│ COMPOSITE                                  ↺  │  reset button only when changed
│ Opacity   ━━━━━━━━━━━━━━━━━━━━━━━●   [ 100% ] │  slider row 28 px, neutral at the right end
│ Fade in                              [ 0:00 ] │
│ Fade out                             [ 0:00 ] │
```

**Audio tab**, replacing today's placeholder (drop the Pan row; the model has no pan):

```
│ LEVEL                                      ↺  │
│ Gain      ━━━━━━━━━━━━━━━●━━━━━━━  [ 0.0 dB ] │  −48 … +24 dB, neutral mark at 0 (two thirds)
│ FADES                                         │
│ Fade in                              [ 0:00 ] │
│ Fade out                             [ 0:00 ] │
```

- The Audio tab acts on the audio clips of the selection: selected audio clips plus the audio partners of selected video clips (`Sequence::linked(id)` filtered to audio tracks). So selecting a shot's picture is enough to set its sound. No audio in the selection: `Select a clip with sound to set its level.`
- Opacity: 0–100 %, step 1 (Shift 0.1). Gain: step 0.1 dB (Shift 0.01), typed values clamp to −96…+24. Value boxes are `ValueField`s. Double-click the slider resets (as grade sliders do), in one undo step. With the keyboard on a slider the arrows step it (Shift ×10), `Home`/`End` go to its ends and `Enter` types.
- Sliders reuse `slider_body` and the grade drag pattern (`begin_grade_drag` / `grade_drag_move` / `grade_drag_end`): live preview, one edit on release.
- Several clips: the edit is one `Edit::Batch` of absolute values. Differing values show `Mixed` in the value box.
- Title clips: the fade rows here mirror the Title tab's (same `TitleSpec` fields, see 2.3).
- **Disabled:** an edge with a transition ignores its fade (`levels.rs`). That fade row shows `—`, 0.6 opacity, tooltip `This edge has a transition, which replaces the fade.` A clip on a locked track shows all rows at 0.6 opacity, tooltip `{V1} is locked.`
- Keys: `Ctrl+Alt+=` / `Ctrl+Alt+-` raise or lower the gain of the selection by 1 dB (`Clip: raise gain 1 dB`, `Clip: lower gain 1 dB`). Palette: `Clip: fade in to playhead`, `Clip: fade out from playhead` (set the fade of each selected clip so it ends or starts at the playhead), `Clip: remove fades`, `Clip: reset opacity`, `Clip: reset gain`.

### 3.2 Fade handles on clips — **should**

Shown on a clip that is hovered or selected, at least 48 px wide, on an unlocked track, for edges without a transition.

```
 hover or selected, clip ≥ 48 px wide
┌──■───────────────────────────────■──┐   ■ 7×7 handle in the top 16 px (the label strip)
│    A001_06150832_C075               │
│ ╱                                 ╲ │   ╱ ramp line from the bottom corner to below the handle
│╱ ▁▂▃▅▆▇▆▅▃▂▁▂▃▅▇▆▅▃▂▁▁▂▃▅▆▇▅▃▂▁    ╲│     the wedge outside the ramp is shaded
└─────────────────────────────────────┘
 ◄► fade in                    fade out ◄►
```

- Handle: 7 × 7 px, radius 2, `clip_text`; its center sits at `x_of(clip start + fade_in)`, kept at least 4 px inside the clip, vertically centered in the label strip. Hit box 11 × 16 px.
- **Hit priority at an edge:** in the top 16 px the fade handle wins; below it the trim zone (section 4). So on clips with handles, edges trim from the body, not from the label strip. Clips narrower than 48 px have no handles and trim at full height.
- Ramp: a 1 px `overlay_line` from the clip's bottom corner to the bottom of the label strip under the handle, so the name stays clear; the wedge between the ramp and the strip filled `theme.sunken` at 0.5. Painted as paths with the clips. Drawn whenever the fade is longer than zero, hovered or not. Audio clips draw the mixer's equal-power curve (a quarter sine).
- Drag horizontally: snapped to frames, and to the playhead when snapping is on (Alt turns snapping off). Clamped so `fade_in + fade_out ≤ duration`. A readout chip (`0:12`, as in 1.3) follows the handle. Release applies one `SetOpacity` (video file or color clip, keeping `value`), `SetGain` (audio, keeping `db`) or `SetGenerator` (title).
- Double-click a handle: removes that fade.
- Tooltip: `Fade in 0:12 · drag to change, double-click to remove`.
- Picture and sound fade separately, linked or not. `Clip: fade in to playhead` is the way to do both at once (select the shot, it covers linked partners when linked selection is on).

### 3.3 Gain line — **later**

Not worth it this round: a clip body is 12 px tall at the base audio row height, too little for a vertical drag. Instead (**should**):

- The waveform is drawn scaled by `Gain::linear()`, so a gain change is visible.
- A gain badge at the right end of the label strip when gain is not 0: `+3.0 dB`, 10 px mono, `clip_text` on `theme.sunken` at 0.5, radius 2, shown when the clip is at least 96 px wide.
- An opacity badge in the same place on video clips when below 100 %: `60%`.

### 3.4 Waveforms on audio clips — **must**

API: `WaveformService::request(spec, priority) -> WaveformTicket`, `WaveformSpec::for_stream(&desc, index)`, `WaveformPriority::{Visible, Background}`, `WaveformEvent::{Progress, Ready, Failed}`, `WaveformTicket::{cancel, set_priority}`, `WaveformService::set_workers`, `on_demand`, `Waveform::peaks_into(range, width, Channels::All, &mut buf)`, `Peak { min, max, rms }`, `Peak::abs_max()`. In fc-app, `waveforms.rs` holds the service and what was asked for, and `ui/wave_tiles.rs` the pictures.

**Drawing.** Replaces the center line in `render_clip`. One-sided, rising from the bottom of the clip body (the area below the label strip), because bodies are short:

- Per pixel column: a peak bar of height `abs_max × gain × body_h` in `clip_audio_wave` at 0.45, and an RMS bar of height `rms × gain × body_h` in `clip_audio_wave` at 0.9 over it. Heights clamp to the body.
- A column whose `abs_max × gain` reaches 1.0 draws its top 2 px in `theme.error`.
- Fades scale the columns under them, so a fade is visible in the waveform.
- Source range for a clip: `clip.source_range()` (speed is already in it), cut to the visible part of the clip; width is the visible pixel width.
- Columns with no audio (`None`) draw nothing.

**Cost.** The timeline redraws up to 30 times a second while playing, so a waveform is never recomputed or painted bar by bar on redraw:

- Render waveforms once into images (`RenderImage`, colors baked in), in tiles 128 device pixels wide that lie on a grid of source time: scrolling, moving and cutting a clip show the same tiles elsewhere, and only newly exposed parts render. Cache key: media, place on the grid, zoom, speed, gain, body height, scale factor, theme, and for clips with fades their `source_in`, `duration` and fades. Keep at most 16 MiB of images, least recently drawn out first, except those on screen.
- During a zoom (Ctrl+wheel) draw the stale tiles stretched (at most eightfold either way); re-render once, 120 ms after the last zoom event (one-shot timer). Where there is no tile yet, the center line shows.

**Requests.**

- Audio clips on screen: `WaveformPriority::Visible`. Other project media: `Background` (the service runs those only when the power profile allows, so nothing extra happens on battery). Hold tickets per media; `cancel()` when the media leaves the project. Finished waveforms off screen are given back once more than 64 MiB is held, and read from the disk cache when they are seen again.
- How many files are worked out at once comes from `Workspace::share_work` (`work_shares.rs`), through `WaveformService::set_workers`: on battery only what is on screen.
- On `PlaybackHealth::at_risk` (section 5.3) the service gets no workers, and no new waveform images are rendered until it clears; existing images stay.

**States.**

| State | Look |
|---|---|
| Ready | waveform |
| Not requested yet / waiting | the center line as today (1 px, `clip_audio_wave` at 0.55) |
| Decoding (`Progress`) | the center line, drawn at full opacity over the fraction done (`WaveformEvent::fraction()`), updated at most every 250 ms (the service's own interval) |
| Failed | center line; the clip's tooltip adds `No waveform: {error}` |
| Clip narrower than 24 px | nothing (as today) |
| Waveforms off | center line |

Command: `Timeline: show waveforms (on / off)`, saved in `Settings`, default on. Stereo is combined (`Channels::All`); split left/right when the body is at least 36 px tall is **later**.

---

## 4. Trimming

Model today: `Edit::Trim { clip, edge, delta, with_linked }` (moves one edge, nothing else moves), `Edit::Roll { clip, delta, with_linked }` (moves a cut, keeps its transition), `Edit::Move`, `Edit::Split`.

**Missing in fc-timeline** (each a single undoable edit, with the same handle and transition checks as `Roll`):

| Edit | Meaning | Needed for |
|---|---|---|
| `Edit::RippleTrim { clip, edge, delta, with_linked }` | Move one edge and shift later material by the change, using the ripple rules in `edit.rs` (linked tracks follow, unlinked stay). A transition on the cut stays. | ripple (**must**) |
| `Edit::Slip { clip, delta, with_linked }` | Change `source_in` only: same place and length on the timeline, different frames. | slip (**should**) |
| `Edit::Slide { clip, delta, with_linked }` | Move a clip between its neighbors: the previous clip's out and the next clip's in follow; the clip's own frames don't change. | slide (**later**) |

A batch of `Trim` + `Move`s is not a substitute for `RippleTrim`: it drops the transition on the cut and gets linked and unlinked tracks wrong.

### 4.1 Two modes, one pointer — **must**

Two modes, shown as a `segmented` control with icons at the left of the timeline header, after the title: `[ ⬉ | ⟛ ]` (`Icon::Pointer`, `Icon::Trim`).

| | **Select mode** (`A`) | **Trim mode** (`T`) |
|---|---|---|
| Drag a clip body | move (as today) | slip (Shift: slide, later) |
| Drag a clip edge | trim, leaving a gap or filling one (as today) | ripple trim |
| `Ctrl`+drag a clip edge | ripple trim | trim without ripple |
| Drag the middle of a cut | roll | roll |
| Drag media onto the lanes (4.2) | place it over what is there | same |
| `Ctrl` while dragging media | insert it; later clips move right | same |
| `Alt` during any drag | snapping off (as today) | same |

Resolve users get `A`, `T`, and the same zones; Final Cut users get slip on the body in the trim tool. Tooltips: `Select mode` `A`; `Trim mode: edges ripple, clip bodies slip` `T`.

**Zones at a cut where two clips touch** (17 px in all; a free edge keeps the plain 6 px `EDGE_GRAB` zone):

```
        outgoing clip          │ gap 1 px │          incoming clip
 ──────────────────┬───────────┼──────────┼───────────┬──────────────────
                   │ trim out  │   roll   │  trim in  │
                   │   5 px    │   7 px   │   5 px    │
 ──────────────────┴───────────┴──────────┴───────────┴──────────────────
```

Cursors: `ResizeLeft` / `ResizeRight` for a one-sided trim (falling back to `ResizeLeftRight` where GPUI lacks them), `ResizeLeftRight` for roll, `ResizeColumn` for ripple. Because cursors alone can't tell ripple from trim everywhere, the hovered zone also lights up: a 2 px bar on the edge being moved, `clip_text` for trim, `accent` for ripple; roll lights both sides. Tooltips: `Roll the cut · keeps its transition`, `Trim`, `Ripple trim · later clips follow`.

Clicking a zone without dragging selects that edit point (`EditPoint { clip, side }`): `Out`, `Both` or `In`. A selected edit point draws a 2 px `accent` bracket on the selected side(s), the full clip height:

```
 Out selected        Both (roll)         In selected
 ─────────┓│         ─────────┓┏────     │┏─────────
          ┃│                  ┃┃         │┃
 ─────────┛│         ─────────┛┗────     │┗─────────
```

### 4.2 Drag behavior — **must**

All trim drags follow one loop, extending `TimelineDrag`:

```rust
TimelineDrag::Trim { clip, edge, ripple: bool, start_x, delta, moving, limit: Option<EditError> }
TimelineDrag::Roll { clip /* outgoing */, start_x, delta, limit: Option<EditError> }
TimelineDrag::Slip { clip, start_x, delta, limit: Option<EditError> }
```

1. Playback pauses when a trim drag starts.
2. On mouse move: convert to frames (`TimeScale::frames_for_dx`), snap (4.4). If the delta changed, preview the edit (0.3 C).
3. Preview passes: keep the delta, draw the clips from the preview sequence, clear `limit`.
4. Preview fails: keep the last delta that passed; store the error in `limit`. The moving edge draws a 2 px `error` bar and the status bar shows the reason (0.3 G) for as long as the pointer is past the limit. Typical: `{clip} has no more frames on that side.`
5. Release: apply the edit with the kept delta. Zero delta: nothing, no undo step.

This replaces the hand-written clamps in `timeline_drag_move` (media length, neighbor, one frame minimum): the model's own checks decide, including handles under a transition, which the hand-written clamps don't know.

Ripple preview draws every clip that shifts at its new place (from the preview sequence), not only the trimmed clip.

Transitions during a trim drag: chips follow the preview. One that would be removed draws in the "would be removed" state (1.3); one that blocks the trim shows as the `limit` reason.

**Several clips** (`ui/timeline/move_drag.rs`). Dragging one of the selected clips moves all of them, and with linked selection their partners, by the same time. Those of its kind also go the same number of tracks up or down, each from its own: if one has no track there, or a locked one, all stay on the tracks they are on and the status bar says why. It is one undo step, all or none: a clip that isn't selected and is in the way refuses it, as for one clip. Snapping looks at the grabbed clip's ends and at the first start and the last end of all that moves. Transitions between two of them go along. What a move or a drop would do is worked out once per drawn frame, however often the mouse reports, as it takes milliseconds with thousands of clips. Pressing on a selected clip without dragging keeps the selection.

**Media onto the timeline** (`ui/timeline/media_drag.rs`). A row or tile of the media browser, or the picture in the source viewer, dragged onto the lanes does what Append, Insert and Overwrite do (`append.rs`: the marked range, linked sound, the timeline's rate from the first shot), for the place under the pointer. It starts at the pointer's frame. It is one undo step; what was placed is selected, and the playhead and the viewer stay.

- **Tracks:** a video track takes the picture, an audio track the sound alone, there and nowhere else. Music and voice held over a video track go to the audio track the commands choose, if it isn't muted and there is room.
- **The sound of a picture** (`sound_room.rs`) cuts into no sound but that of the shots on the picture's track: not into the music under B-roll on V2. It goes on the audio track of the picture track's number if that is empty there, or if all it would go over is linked to clips on the picture's track; else on the first audio track that is neither locked nor muted and has room for all of it; else on a new audio track. So a shot replaced on V1 loses its sound on A1, and where the sound of the shot before runs on under the cut, it ends at the new clip, or the sound of the replaced shot would go on beside the new one. The sound of several clips goes on one track; that of a clip without a picture among them goes over the sound of replaced shots only. Nobody would hear it on a muted track, and unmuting that later would be a surprise: one is used only beside its picture or where the pointer is. When it isn't the one beside the picture, the label at the pointer says so while the lanes show the drop, as that track may be out of view (`Sound on A3`, `Sound on a new track, A3`), and so does the message after it (`Placed Coast · its sound is on A3`). The Overwrite, Insert and Append commands do the same: nothing on the timeline shows their targets, and with V1 locked they would cut the music on A2. Music itself still goes over the music track when Overwrite places it, over a muted one only if there is no other.
- **New tracks:** while media is held, a strip like the Toolbox's (2.1) stands above the lanes for a picture, `New video track`, and one below them for a sound, `New audio track`. The lower one also lights up when the sound of a picture gets a new track.
- **`Ctrl`** (`Cmd` on macOS) inserts instead of placing over what is there, as the Insert command does: on the tracks the clip goes on, and on those of clips linked to what moves, the clip under the point is split and later ones move. Other tracks stay as they are, so a song on a track of its own is neither split nor moved. The sound goes beside the picture unless that would split a clip or move a locked track that the picture leaves alone; else where nothing has to move for it, or on a new track. `Ctrl` can be pressed and let go of during the drag. `Ctrl` or `Shift` held at the press change the selection, as ever.
- **Several selected** go in one after the other, in the browser's order. Pressed without a drag, the clip under the pointer is the only one selected when the button is let go.
- **Refused:** a clip that is still being read, missing, replaced or without sound for an audio track, and a locked track, say why in the status bar and in the label at the pointer, which otherwise names what is held until it is over a place that takes it. Dropped there, nothing changes and the reason stays as a message.
- Start and end snap (4.4). At the left and right edge of the lanes (28 px), the timeline scrolls, for the Toolbox's rows too. The wheel, zoom, `Esc` and a drop elsewhere are as for the Toolbox (1.6).

### 4.3 Feedback in the viewer

**Readouts — must.** While a trim drag is active (and for 1.5 s after a keyboard trim), the viewer chrome changes; nothing is drawn over the picture:

```
┌ [ Source | Timeline ]   Trim out · A001…C075                     ▭ Camera proxy ┐  header 32
│                                                                               │
│                         picture (see below)                                   │
│                                                                               │
├───────────────────────────────────────────────────────────────────────────────┤
│ −0:12                   ⏮  ‹  ▶  ›  ⏭                    3:04 → 2:16          │  transport 40
└───────────────────────────────────────────────────────────────────────────────┘
```

- Header note: `Trim out · {clip}`, `Trim in · {clip}`, `Ripple out · {clip}`, `Ripple in · {clip}`, `Roll · {outgoing} → {incoming}`, `Slip · {clip}`.
- Transport left (where the timecode is): the delta, signed, mono, `accent_text`: `−0:12`, `+1:03`.
- Transport right (where the duration is): the clip's length before and after, `3:04 → 2:16`. Roll: both clips, `3:04 → 2:16 · 5:00 → 5:12`. Slip: the new source in and out timecodes.
- Transport buttons are inert during the drag (0.6 opacity).

**Picture, one-up — must.** The timeline transport shows the preview sequence (`Transport::load(Program::Timeline(preview))`) and seeks to the frame at the moving edit point: the last frame of the clip for an out edge (`new end − 1 frame`), the first for an in edge, the first frame of the incoming clip for a roll, the clip's new first frame for a slip. On release the real sequence loads (as after any edit) and the playhead returns to where it was before the drag. Seeks are latest-wins (the `Latest<T>` helper in `viewer.rs`).

**Picture, two-up for roll and slip — should.** The outgoing clip's last frame on the left and the incoming clip's first frame on the right, each letterboxed in half the picture area (2.4) with an 8 px `viewer_bg` gutter. Slip shows the clip's new first and last frames. `Transport::show_pair(left, right)` asks for both on the preview sequence (`Engine::show_pair`, `VideoSink::show_pair`); the next seek, play or change of program leaves. The decode thread takes the sides in turn and each is shown when it is there. A half is 16:9 too, about half as large, so titles and letterboxing look like the one picture. A side that can't be decoded leaves its half as the picture alone would be drawn: without that file. Where only one picture can be shown (no video surface, a viewer too small for two), the one-up rule above applies. Labels under each half are not possible over the picture; the header note names the two clips in left-to-right order, which is enough.

### 4.4 Snapping — **must**

Unchanged rules, more targets:

- Targets (`snap_targets`): clip starts and ends on all tracks except the clips being moved, the playhead, zero, **plus** timeline marks in and out, and transition span starts and ends.
- Distance 8 px (`SNAP_PX`); results always land on frames (`snap_to_frame`).
- `N` toggles snapping; `Alt` held flips it for one drag (today it only turns it off: with snapping off, Alt turns it on).
- **Snap line:** when a drag is snapped, a 1 px `accent` line the full height of the lanes at the target time, with 5 px triangles at its top and bottom. This is new: snapping is invisible today.
- The playhead dragged on the ruler snaps to the same targets (minus itself).

### 4.5 Keyboard trims — **must** (nudge, roll, to-playhead), **should** (rest)

| Key | Command | What it does |
|---|---|---|
| `A` / `T` | `Select mode` / `Trim mode` | 4.1 |
| `V` | `Select nearest edit point` | Selects the cut nearest the playhead on the focus track (section 6) as `Both`, and moves the playhead to it. |
| `U` | `Edit point: switch side (out / roll / in)` | Cycles the selected edit point `Both → Out → In → Both`. |
| `,` / `.` | `Nudge one frame left` / `right` | By selection: edit point `Both` → `Roll`; `Out` or `In` → `Trim` in Select mode, `RippleTrim` in Trim mode; clips → `Move` in Select mode, `Slip` in Trim mode; a transition → duration (1.4). Nothing selected: `Select a clip or an edit point to nudge.` |
| `Shift+,` / `Shift+.` | `Nudge five frames left` / `right` | Same, 5 frames. |
| `Shift+[` / `Shift+]` | `Trim start to playhead` / `Trim end to playhead` | `Edit::Trim` on the clip under the playhead on the focus track (and linked), leaving a gap. |
| `Ctrl+Shift+[` / `Ctrl+Shift+]` | `Ripple start to playhead` / `Ripple end to playhead` | `Edit::RippleTrim`, closing the gap. Resolve's keys. |
| `↑` / `↓` | `Go to previous edit` / `next edit` | Exists. With an edit point selected, the selection moves to the cut the playhead lands on, keeping its side. |
| `Esc` | `Deselect` | Exists; also cancels a drag in progress without applying it (new). |

Each nudge is one undo step. Nudges that hit a limit do nothing and show the reason (0.3 G). After a nudge the viewer shows the edit-point frame and readout as in 4.3 for 1.5 s, then returns to the playhead frame (one-shot timer).

Not in this round (**later**): extend edit, dynamic JKL trimming, asymmetric trims, a numeric `+12` entry.

---

## 5. Transport

API: `Transport::{play(rate), pause, seek, status, supports_rate}`, `transport::shuttle(current, forward)` (1, 2, 4, 8 each way), `fc_playback::PlaybackHealth { at_risk, quality }`, `PreviewQuality::{Full, Reduced}`, `Engine::on_health`, `Engine::health()`, `Shown::Frame { gpu, width, height }`.

### 5.1 J / K / L — **must** (UI), engine work tracked in `TODO.md`

The key handling exists (`Workspace::shuttle_to`). What the user sees is new:

| Keys | Result |
|---|---|
| `L` | Play at 1×; again 2×, 4×, 8×. From reverse: stop first, then 1× on the next press. |
| `J` | Reverse at 1×; again 2×, 4×, 8×. |
| `K` | Stop. |
| `K` held + `L` / `J` tap | One frame forward / back (**should**). |
| `K` held + `L` / `J` held | Half speed forward / reverse (**later**). |
| `Space` | Play at 1× or pause, whatever the shuttle rate was. |

**Rate chip.** A fixed 40 px slot right of the transport buttons, so the buttons never shift:

```
│ 00:00:07:12              ⏮  ‹  ⏸  ›  ⏭   2×                    00:00:17:12 │
│ 00:00:07:12              ⏮  ‹  ⏸  ›  ⏭  −4× 🔇                 00:00:17:12 │
```

- Empty when paused or at 1×. Otherwise `2×`, `4×`, `8×`, `−1×`, `−2×`, `−4×`, `−8×`, `½×`, mono 11 px, `accent_text`.
- The play button shows Pause whenever the rate is not zero.
- Sound: normal at 1×; played fast without pitch correction at 2×; off above 2× and in reverse. When off, a 12 px `Icon::SpeakerOff` in `text_dim` follows the chip, tooltip `Sound is off above 2× and in reverse.`
- Reverse stops at the start, forward at the end; the chip clears.
- Until the engine supports a rate (`supports_rate` is false) keep today's fallback and its one-time message `Playback runs at 1× for now: L plays, J steps back one second`. The chip shows only rates the transport actually reports in `TransportStatus::rate`.

### 5.2 Scrubbing — **must**

- Click or drag on the ruler (exists). Add: the playhead snaps to targets (4.4); dragging past the left or right edge of the lanes scrolls the timeline while the button is held (30 steps a second, only during the drag).
- Seeks are latest-wins; the viewer shows the newest frame it has (engine item "latest-request-wins seek mailbox" in `TODO.md`). The UI never queues seeks.
- No sound while scrubbing. Audio scrubbing is **later**.
- Click the timecode box left of the ruler (over the track headers): it becomes a `TextInput` for a timecode; `Enter` seeks, `Esc` cancels. Accepts `1:02:03:04`, `12:00` (seconds:frames), `+12` and `−12` (frames from here). Invalid text: `error` border, no seek. Command: `Go to timecode…` `Ctrl+G`. **should**

### 5.3 When playback degrades — **must**, and quiet

`Engine::on_health` reaches `Workspace::set_health` through `PlaybackHub`; it redraws only when the health changes, and the engine holds a state for 2 s before leaving it, so it can't flicker. What the status bar says is in `fc-app/src/decode_status.rs`.

| Situation | What the user sees |
|---|---|
| `at_risk`, quality still `Full` | Nothing. Thumbnails and waveforms pause (`Workspace::share_work` gives them no workers). |
| `quality == Reduced` | A 6 px dot in `accent_text` left of the viewer header's quality label (`● Camera proxy`). Tooltip on the button: `Preview stepped down to {1280×720} to keep every frame on time. It returns to full size when playback is steady.` The status bar's decode item appends ` · preview {720p}`. |
| Back to `Full` | The dot and the suffix go away. No message. |
| Decoder fell back to software (`Shown::Frame { gpu: false, fallback, .. }`) | The status bar already says `CPU decode`. Its tooltip adds the reason, from the cause the decoder gives (`fc_media::FallbackCause`), in plain words: `Decoded on the CPU: {card} can't decode this file's format`. The decoder's own words are in the trace. |
| Frames decoded on the GPU but copied through memory | The tooltip only: `Decoded on the GPU, then copied through memory: {reason}` |
| `LateSound::Gaps(file)` or `GivenUp(file)` (`Engine::on_late_sound`) | An alert under the top bar (`fc-app/src/late_sound.rs`): `The sound has gaps: “{file}” can't be read fast enough. …`, or `Playing without sound: …` once playback gave up on it. Told once, when gaps keep coming: three without half a minute of sound without any in between. It goes when sound has played that long without a gap (`LateSound::Over`), or the project closes; hidden with `✕`, it stays away until then. |
| Frames still dropped while `Reduced` | The decode item's text brightens from `text_dim` to `text` and appends ` · dropping frames`. Its tooltip adds one suggestion: on originals, `Switch the viewer to Camera proxy for smooth playback.`; on proxies, nothing more. |

Sizes in the copy come from `PreviewQuality::render_size(full)`. No toasts, no color beyond the dot, nothing while paused (a paused frame is always shown at full quality).

Built. `PlaybackHealth::dropping` says that frames are still dropped while reduced, until two seconds after the last one.

---

## 6. Track names and headers — **must** (names, focus), **should** (menu, resize)

**Missing in fc-timeline:** `Track::name() -> Option<&str>` (saved, optional field; old files load without it) and `Edit::RenameTrack { track: TrackId, name: Option<String> }` (label `"Rename track"`). Existing: `Edit::AddTrack { kind, index }`, `Edit::RemoveTrack { track }`, `Edit::SetTrackFlags`.

### 6.1 Layout

The headers are 164 px wide (116 before) so a name fits beside the buttons.

```
 164 px
┌──┬───────────────────────────────────────┐
│▌ │ V2  Titles                  🔒  👁    │  video: id, name, lock, show/hide
├──┼───────────────────────────────────────┤
│  │ V1  Picture                 🔒  👁    │
├──┼───────────────────────────────────────┤
│  │ A1  Sound               🔒  🔈  🎧   │  audio: lock, mute, solo
├──┼───────────────────────────────────────┤
│  │ A2  Music               🔒  🔈  🎧   │
└──┴───────────────────────────────────────┘
 2 px focus bar │ 10 px pad │ id 22 px │ 4 px │ name (flex, ellipsis) │ buttons 22 px each │ 4 px pad
```

- ID (`V1`, `A2`): mono 11 px, `text_dim`, fixed 22 px. Always shown: keys and messages refer to tracks by ID.
- Name: 12 px semibold, `text_muted`, ellipsis. Unnamed tracks show nothing after the ID.
- Buttons as today (22 px, `icon_toggle`).
- `Workspace::track_label` keeps returning the ID. Add `track_title(track) -> String`: `V2 Titles` or `V2`, used in the inspector's Track row and in messages.

### 6.2 States

| State | Look |
|---|---|
| Normal | above |
| Hover | name area `theme.hover`; tooltip `Double-click to rename` `F2` |
| Focus track | 2 px `accent` bar on the header's left edge; ID in `text` |
| Renaming | the name is a `TextInput`, 20 px tall, filling the name area |
| Locked | lock lit (`accent_soft`); lane veil (exists) |
| Muted / hidden | icon lit; clips at 0.45 (exists) |
| Solo | headphones lit; other tracks of that kind draw their clips at 0.45 |
| Drop target (a clip is dragged onto it) | header `accent_soft` |
| Drop refused (locked or wrong kind) | no highlight; the dragged clip stays on its last valid track (exists) |

### 6.3 Interactions

- **Focus track:** keyboard commands that need a track (`V`, `Ctrl+T` without a selection, trim to playhead, rename) use it. Clicking a header or selecting a clip sets it. `Ctrl+↑` / `Ctrl+↓`: `Focus track above` / `below`. Default: V1. Stored in `TimelineUi`, not in the project.
- **Rename:** double-click the name area, or `F2` (`Track: rename`) for the focus track. `Enter` or blur commits one `Edit::RenameTrack`; `Esc` cancels; empty text clears the name. Up to 64 characters.
- **Right-click a header** (`Menu`): `Rename  F2` · `Add video track above` (or `Add audio track below`) · `Delete track` · separator · `Lock` / `Unlock` · `Hide` / `Show` (or `Mute` / `Unmute`) · `Solo`.
- **Delete track** has no confirmation: one `Edit::RemoveTrack`, then the notice `Deleted {V2 Titles} with {3} clips.` `[Undo]`. An empty track deletes with no notice. The last video track and last audio track can't be deleted: the row is disabled, tooltip `A timeline keeps at least one video and one audio track.`
- Palette: `Track: add video track`, `Track: add audio track`, `Track: delete`, `Track: delete empty tracks`, `Track: lock / unlock`, `Track: mute / unmute`, `Track: solo`.
- **Resize** (**should**): drag the 1 px divider between headers and lanes, 116–260 px, saved as `Layout::track_header_width`. Below 140 px the name is dropped and the ID alone shows, with the name in its tooltip; while it is typed, its field takes the buttons' place.

---

## 7. Deliver page — **must**

API: `fc_export::{Preset, PresetStatus, available_presets, ExportJob, ExportContext, ExportHandle, ExportEvent, ExportProgress, ExportReport, ExportError, CancelToken, suggests_queueing}`. `ExportHandle::spawn(job, ctx, make_renderer)` starts a job on its own thread; `ExportHandle::events()` yields `Started`, `Progress`, `Validating`, `Finished`, `Failed`, `Cancelled`; `ExportHandle::cancel()` stops it. The renderer comes from `fc_export::d3d11` and is built in the app's platform wiring (`platform.rs`), not in `ui/`.

### 7.1 Panel

The right panel (min 380 px) keeps its header and preset list. On this page it is as tall as the window's content, beside the viewer and the timeline, so the preset, range and destination show without scrolling from a window height of 600 px. Changes: a Range control, a real Destination, the Power checkbox goes away, and the queue lives under the settings in the same scroll.

```
┌ Export  Entire timeline ───────────────────────┐  header 32
│ PRESET                                         │
│ ┌────────────────────────────────────────────┐ │
│ │ ◉ 4K HEVC 10-bit master              [GPU] │ │  as today
│ │   3840 × 2160 · HEVC 10-bit · AAC          │ │
│ └────────────────────────────────────────────┘ │
│ ┌ ○ 1080p H.264 for sharing            [GPU] ┐ │
│ ┌ ○ 4K ProRes 422 HQ master    [Unavailable] ┐ │
│ RANGE                                          │
│ [ Entire timeline | In to out ]      00:02:14  │  segmented + length
│ DESTINATION                                    │
│ Folder   D:\Films\Trip                [Choose…]│  path, middle-ellipsis
│ Name     [ Trip — Test cut            ] .mp4   │  TextInput + fixed extension
│ Resolution 3840 × 2160     Frame rate 24 fps   │  today's OUTPUT grid, unchanged
│ Video HEVC 10-bit 4:2:0    Audio AAC · 48 kHz  │
│ QUEUE                                  Clear   │
│ (rows, 7.3)                                    │
├────────────────────────────────────────────────┤
│ [            ⬆ Export                        ] │  footer, 7.2
│ Renders from the original media, now.          │
└────────────────────────────────────────────────┘
```

| Control | Behavior |
|---|---|
| Preset | As today. Until the user chooses one, the first this computer can write. Add `↑`/`↓` when the list has focus. `NextExportPreset` stays. |
| Range | `In to out` is disabled without marks (0.6 opacity; tooltip `Mark a range with I and O on the timeline.`). With marks it is chosen by default. Replaces the header note as the control; the note still echoes the choice. |
| Folder | Default: the last folder used (new field in `Settings`), else the project file's folder, else the user's Videos folder. `Choose…` opens the OS folder dialog (`cx.prompt_for_paths` with `directories: true`). Command: `Deliver: choose folder…`. |
| Name | Default `{project} — {sequence}`. Characters a file name can't hold are refused as typed. |

**Inline checks** under the Name row, one line, 11 px, and the export buttons disable when the line is an error:

| Condition | Line |
|---|---|
| File exists | (info, `text_dim`) `A file with this name exists. This export will be saved as “{Trip — Test cut (2).mp4}”.` with a checkbox `Replace it instead` (sets `ExportJob::overwrite`). It is about the file the page shows: one put at that name later, changed since or taken into a project is not replaced, and the export goes to the next free name. |
| Name taken while exporting | The finished file goes to the next free name; the notice adds `The name {Trip.mp4} was taken meanwhile.` |
| Folder missing or read-only | (error) `Can't write to this folder. Choose another.` |
| Output would be a project source | (error) `That file is one of this project's sources. Choose another name.` (fc-export refuses this too; say it before the click.) |
| Preset unavailable | (error) `This computer can't write this preset.`, with why in plain words below it (`cannot_write`): it takes a graphics card that can write it, for example. What each encoder said (`PresetStatus::reason()`) is in the tooltip and the log. |
| Still checking encoders | (info) `Checking encoders…` (buttons disabled until `PresetCheck` is ready). |
| Empty timeline or zero-length range | (error) `Nothing to export: the timeline is empty.` |
| The file would be larger than the disk takes (FAT32) | (error) `Files on that disk can't be larger than {4.3 GB}, and the export needs about {9.1 GB}. Choose a folder on another disk, one that isn't formatted as FAT32.` |
| Offline media in the range | (error) `{2} clips are offline: {A001…C075, A001…C076}. Relink them first.`, with a `Relink…` button |
| Another file is where a source in the range was | (error) `{1} clip was replaced by another file: {A001…C075}. Relink it first.`, with the button. Looked at again when a waiting export's turn comes. |
| A LUT drawn in the range can't be used | (error) `The LUT {look.cube} is missing. Choose it again in Color.` (or `can't be read`, `is not a .cube LUT`, `holds a 1D LUT, and Framecut uses 3D ones`). One at strength 0 isn't drawn and doesn't count. |

### 7.2 Footer: one button plugged in, two on battery

**Plugged in** (`suggests_queueing(&profile)` is false):

```
│ [            ⬆ Export                        ] │   primary, 32 px, full width
│ Renders from the original media, now.          │
```

**On battery** (`suggests_queueing` is true):

```
│ [ 🕓 Export when plugged in ] [ Export now ]   │   primary (flex) + plain button
│ On battery. Exporting now uses 2 threads and   │
│ takes longer.                                  │
```

- `Ctrl+E` (`Deliver: export`) does the primary action for the current power state, from any page. `Deliver: export now` and `Deliver: export when plugged in` are in the palette.
- While something stops the export, the buttons are disabled and the caption under them is the first error line: in a low window the line under the name is scrolled out of sight.
- The thread count in the copy is `ExportThreads::from_profile(&profile).total()`.
- There is no dialog, no reminder and no badge asking the user to plug in. The choice is made once per job, on the button. `Workspace::wait_for_power` and the `ToggleWaitForPower` command are removed.
- A job is added to the queue either way; with nothing running it starts at once. The panel does not change page or steal focus.
- While a job runs, the button still adds more jobs. Its label reads `Add to queue` when the queue has a running job.

A job is a snapshot: `ExportJob::new(Arc::new(self.sequence().clone()), range, preset, output)`. Editing continues; later edits are not in it.

### 7.3 Queue

One job runs at a time, in order. Rows are 48 px, two lines; a running job has a 2 px progress bar along its bottom edge (`accent` on `theme.active`).

```
│ Trip — Test cut.mp4                                     [Cancel] │
│ 4K HEVC 10-bit · 62% · 1.4× · about 0:41 left                    │
│▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓▓░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░│
```

| State | Second line | Buttons | From |
|---|---|---|---|
| Waiting for power | `🕓 Starts when you plug in` | `Start now` · `Remove` | queued with "when plugged in", or its turn came on battery |
| Queued | `Waiting for {file} to finish` | `Remove` | another job is running |
| Starting | `Starting…` | `Cancel` | spawned, before `ExportEvent::Started` |
| Rendering | `{preset} · {62}% · {1.4}× · about {0:41} left` | `Cancel` | `ExportEvent::Progress`: percent from `frames_done / frames_total`, speed from `speed`, time left from the two |
| Finishing | `Checking the file…` | `Cancel` | `ExportEvent::Validating` |
| Done | `✓ {1.2 GB} · took {1:36} · {1.4}×` (`✓` in `theme.ok`) | `Show in folder` · `Remove` | `Finished(report)`: `bytes`, `wall`, `speed` |
| Done with warnings | as Done, plus a `Icon::Warning` in `accent_text` whose tooltip lists `report.warnings` | same | |
| Failed | the error text in `theme.error`, up to two lines, full text in the tooltip | `Retry` · `Remove` | `Failed(message)` |
| Cancelling | `Cancelling…` | none | after `Cancel`, until `Cancelled` |
| Cancelled | `Cancelled` | `Retry` · `Remove` | `Cancelled` |

- Empty queue: one line, `text_dim`: `No exports yet.`
- `Clear` (section title, right) removes Done, Failed and Cancelled rows; shown only when there are some.
- `Cancel` acts at once, no confirmation (`Retry` re-queues the same snapshot). fc-export removes its own partial file.
- If the sequence changed after a waiting job was queued, its second line appends ` · timeline as of {14:32}`.
- Progress repaints at most twice a second while the Deliver page is visible, and nothing repaints for it elsewhere except the status item below (once a second).
- Keyboard: the queue rows are focusable; `Del` removes or cancels the focused row; `Enter` runs its first button.

**Power changes** (driven by `Workspace::set_power_profile`, which already receives every change; no polling):

- Battery → plugged in: waiting jobs start in order. Notice (info): `Plugged in: exporting {file}.`
- Plugged in → battery: the running job keeps going with the smaller budget, from its next picture on (`ExportShare`; an encoder and decoders on the CPU keep the threads they were opened with, so the encoding side and the decoding side take turns). Jobs behind it become Waiting for power when their turn comes. No notice. Plugged in again, it speeds up.

**Beside other work.** While something plays, the export gives way: `fc-app`'s `work_shares.rs` divides the CPU between playback, the export, thumbnails, waveforms and imports whenever one of them starts or stops (`fc_power::WorkBudget`), and the export takes its new share the same way. Its file is the same whatever it had.

**Outside the page.** While a job runs, a status-bar item sits left of the frame rate on every page: `⬆ Exporting 62%` (`text_muted`); click goes to Deliver. With only waiting jobs: `🕓 1 export waiting for power`. On completion, notice (info, 10 s): `Exported {file} ({1.2 GB}) in {1:36}.` `[Show in folder]`. On failure, notice (error): `Export failed: {message}` `[Open Deliver]`. No sound, no OS notification this round.

**Quit with jobs.** The second allowed modal, through the existing `window.prompt`: running job: `An export is running. Quit and cancel it?` · `Keep exporting` · `Quit`. Only waiting jobs: `{1} export is waiting for power and won't run if you quit.` · `Stay` · `Quit`. The queue is not saved across launches this round (**later**).

---

## 8. Startup recovery — **must**

Today: autosave writes a recovery copy to `project_file::autosave_dir()` (`…/Framecut/Autosave/{name}-{hash}.framecut`, or `{name}.framecut` for a never-saved project) 3 minutes after the first unsaved change, and a successful save deletes it. Nothing reads these files back.

### 8.1 What counts as recoverable

A recovery copy exists and is newer than the saved project file (or the project was never saved). A copy older than its saved file is stale: delete it quietly at startup.

Text still being typed into a title counts as a change: the copy holds it as far as it is typed, though the project gets it only when it is committed. Text taken back with `Esc` leaves no copy of its own.

**Missing (app side, `project_file.rs`):**

- The recovery file name holds only a hash of the original path, so the path can't be read back. Write a sidecar next to each copy, `{stem}.framecut.json`: `{ "original": "D:\\Films\\Trip.framecut" | null, "name": "Trip", "autosaved_unix": 1797516720 }`.
- `project_file::list_recoveries(dir: &Path) -> Vec<Recovery>` with `Recovery { copy: PathBuf, original: Option<PathBuf>, name: String, autosaved: SystemTime, saved: Option<SystemTime> }`, stale ones removed. Runs on a background thread at startup; the window never waits for it.
- Choosing `Don't Save` in the unsaved-changes prompt must delete that project's recovery copy and sidecar. So a copy that exists at startup always means the app ended without the user deciding.

### 8.2 The recovery bar

Not a dialog. A 32 px bar between the top bar and the page, `theme.bar` fill, 1 px `border` below, 12 px side padding. It pushes the page down; the viewer bounds follow.

One project:

```
┌──────────────────────────────────────────────────────────────────────────────────────────────┐
│ 🕓 Framecut closed with unsaved changes to Trip. Autosaved today 14:32.   [Restore] [Discard] ✕│
└──────────────────────────────────────────────────────────────────────────────────────────────┘
```

Several:

```
│ 🕓 3 projects have autosaved changes that were never saved.                       [Review ▾] ✕│
├──────────────────────────────────────────────────────────────────────────────────────────────┤
│ Trip          D:\Films\Trip.framecut          today 14:32            [Restore] [Discard]     │  rows 30 px
│ Wedding       D:\Films\Wedding.framecut       yesterday 22:10        [Restore] [Discard]     │  up to 5, then scroll
│ Untitled      never saved                     12 Dec 09:05           [Restore] [Discard]     │
```

- `🕓` is `Icon::Clock` in `accent_text`. Text 12 px. `Restore` is an `accent_button`; `Discard` a plain `button`; `✕` an `icon_button` with the tooltip `Hide for now. The copies are kept.`
- Times: `today 14:32`, `yesterday 22:10`, else `12 Dec 09:05`.
- The bar shows at startup when `list_recoveries` returns any, and when a project is opened (Open, command line) that has a newer copy: `Trip has autosaved changes from today 14:32 that were never saved.` `[Restore]` `[Discard]` `✕`.
- It does not take focus. Commands: `Recovery: restore autosaved copy`, `Recovery: discard autosaved copy` (both act on the single or first listed copy), `Recovery: show autosaved copies` (reopens a hidden bar).

| Action | Result |
|---|---|
| `Restore` | If the current project has unsaved changes, the existing `confirm_discard` flow runs first. Then `Project::load(copy)`; the workspace opens it with `ProjectFile` pointing at the **original** path and marked dirty (title `Trip* — Framecut`). The user's file is untouched until they save, and saving keeps the previous version as `.bak` (fc-timeline does this). The recovery copy stays until that save. Notice: `Restored the autosaved copy of Trip. Save to keep it.` The row leaves the bar. |
| `Discard` | The copy and sidecar are renamed with a `.discarded` suffix (not deleted). The row becomes `Discarded the autosaved copy of Trip.` `[Undo]` until the bar closes. `.discarded` files are deleted at the next startup. |
| `✕` | Hides the bar for this session. Files stay; the bar returns next launch. |
| Copy can't be read (`FileError`) | The row's time is replaced by `Can't be read: {error}` in `theme.error`; only `Discard` is offered. |
| Restored project lost transitions | The notice from 1.5 follows the restore notice. |

Never-saved projects restore as untitled and dirty (`ProjectFile::new(name)`).

---

## 9. Priorities at a glance

| Feature | Must | Should | Later |
|---|---|---|---|
| Transitions | add (key, menu), chip, duration drag, inspector, short-handle fallback, removal notice | Toolbox drag and drop | per-user default duration and kind |
| Titles | add, Title tab (template, text, color, fades, safe margins), clip names, place-and-date date fill | guides in viewer, weight, curve, size per line, coordinates helper | color picker, more than two lines, inline editing on the picture |
| Levels | opacity and gain in the inspector, fades in the inspector | fade handles on clips, gain and opacity badges, gain keys | gain line, keyframes |
| Waveforms | drawn on audio clips, cached images, hidden rules | progress line while decoding | split stereo |
| Trimming | modes, zones, roll, ripple (needs `RippleTrim`), drag loop with limits, readouts, one-up picture, snap line, nudge keys | slip, two-up, `K`+`J`/`L` step | slide, extend edit, dynamic trim |
| Transport | rate chip, health indicator, playhead snapping | timecode entry, auto-scroll while scrubbing | audio scrub, loop, half speed |
| Track headers | names (needs model), focus track, rename | menu, add and delete commands, resize | per-track height, meters |
| Deliver | range, destination, checks, export, queue, cancel, battery buttons, status item | warnings, size estimate | saved queue, re-budget on power change, OS notification |
| Recovery | bar, restore, discard, sidecar | "opened project has a newer copy" variant | version history |

**Status, 23 December 2026.** Every Must and every Should is built. The tests are next to the code: `transitions.rs`, `titles.rs`, `safe_guides.rs`, `toolbox.rs`, `levels.rs`, `waveforms.rs`, `transport.rs`, `export_queue.rs`, `recovery.rs` and `ui/timeline/` in `fc-app`.

---

## 10. Commands to add

Add to the `commands!` table. Context `EDITOR` unless noted. Keys are GPUI keystrokes; none clash with the current table. Existing labels keep their style (`Area: verb`).

| Action | Label | Keys |
|---|---|---|
| `SelectMode` | `Select mode` | `a` |
| `TrimMode` | `Trim mode` | `t` |
| `SelectNearestEditPoint` | `Select nearest edit point` | `v` |
| `SwitchEditSide` | `Edit point: switch side (out / roll / in)` | `u` |
| `NudgeLeft` / `NudgeRight` | `Nudge one frame left` / `right` | `,` / `.` |
| `NudgeLeftMany` / `NudgeRightMany` | `Nudge five frames left` / `right` | `shift-,` / `shift-.` |
| `TrimStartToPlayhead` / `TrimEndToPlayhead` | `Trim start to playhead` / `Trim end to playhead` | `shift-[` / `shift-]` |
| `RippleStartToPlayhead` / `RippleEndToPlayhead` | `Ripple start to playhead` / `Ripple end to playhead` | `shift-q` or `secondary-shift-[` / `shift-w` or `secondary-shift-]` (the brackets can't be typed with Ctrl on an Italian keyboard) |
| `AddCrossDissolve` | `Transition: add cross-dissolve` | `secondary-t` |
| `AddDipToBlack` / `AddDipToWhite` | `Transition: add dip to black` / `to white` | |
| `TransitionCenter` / `TransitionEndAtCut` / `TransitionStartAtCut` | `Transition: center on cut` / `end at cut` / `start at cut` | |
| `RemoveTransition` | `Transition: remove` | |
| `AddTitle` / `AddLowerThird` / `AddPlaceAndDate` | `Title: add title` / `add lower third` / `add place and date` | |
| `AddSolidColor` | `Clip: add solid color` | |
| `EditTitleText` | `Title: edit text` | `enter` |
| `RefillTitle` | `Title: fill again from the clip underneath` | |
| `ToggleSafeGuides` | `Viewer: show safe-area guides (on / off)` | |
| `GainUp` / `GainDown` | `Clip: raise gain 1 dB` / `lower gain 1 dB` | `secondary-alt-=` / `secondary-alt--` |
| `FadeInToPlayhead` / `FadeOutFromPlayhead` | `Clip: fade in to playhead` / `fade out from playhead` | |
| `RemoveFades` / `ResetOpacity` / `ResetGain` | `Clip: remove fades` / `reset opacity` / `reset gain` | |
| `ToggleWaveforms` | `Timeline: show waveforms (on / off)` | |
| `CopyClips` / `CutClips` / `PasteClips` | `Copy clips` / `Cut clips (leave gap)` / `Paste clips at playhead` | `secondary-c` / `secondary-x` / `secondary-v` |
| `PasteInsert` | `Paste clips at playhead and move later ones right` | `secondary-shift-v` |
| `DuplicateClips` | `Duplicate clips` | `secondary-d` |
| `CopyGrade` / `PasteGrade` | `Color: copy grade` / `paste grade` | `alt-c` / `alt-v` |
| `ShowToolbox` | `Show toolbox` | |
| `FocusTrackAbove` / `FocusTrackBelow` | `Focus track above` / `below` | `secondary-up` / `secondary-down` |
| `RenameTrack` | `Track: rename` | `f2` |
| `AddVideoTrack` / `AddAudioTrack` | `Track: add video track` / `add audio track` | |
| `DeleteTrack` / `DeleteEmptyTracks` | `Track: delete` / `delete empty tracks` | |
| `ToggleTrackLock` / `ToggleTrackMute` / `ToggleTrackSolo` | `Track: lock / unlock`, `Track: mute / unmute`, `Track: solo` | |
| `GoToTimecode` | `Go to timecode…` | `secondary-g` |
| `ExportPrimary` | `Deliver: export` | `secondary-e` |
| `ExportNow` / `ExportWhenPluggedIn` | `Deliver: export now` / `export when plugged in` | |
| `ChooseExportFolder` | `Deliver: choose folder…` | |
| `RestoreRecovery` / `DiscardRecovery` / `ShowRecoveries` (context `WORKSPACE`) | `Recovery: restore autosaved copy` / `discard autosaved copy` / `show autosaved copies` | |

**Held keys** (`held_keys.rs`). Steps, nudges, zoom, undo and redo repeat while their key is held. Commands that make no sense twice in a row run once per press: split, marks, append, insert, overwrite, paste, duplicate, trims to the playhead, add transition, switch side, the toggles, save and export. On macOS keys pressed with Cmd are left out, as letting go of them isn't reported. A held delete, cut or paste grade says nothing when there is nothing left to do.

Remove `ToggleWaitForPower`. `DeleteSelection` and `Deselect` gain the behaviors in 1.4 and 4.5. `display_keys` needs `,` `.` `[` `]` and `f2` to print as themselves (`F2`).

---

## 11. Missing APIs, in one place

Built since: everything in `fc-timeline`, compositing, the mixer's envelopes, `CatalogEntry::location()`, the fallback reason, `set_guides` and `show_pair`. Still missing: rates other than 1× and reverse (cut from v1).

| Crate | What | Used by | Blocks |
|---|---|---|---|
| fc-timeline | `Project::preview(seq, &Edit) -> Result<(Sequence, Created), EditError>` | 0.3 C, all drags | nothing (clone-and-apply works meanwhile) |
| fc-timeline | `Edit::RippleTrim` | 4 | ripple trims |
| fc-timeline | `Edit::Slip` | 4 | slip |
| fc-timeline | `Edit::Slide` | 4 | slide (later) |
| fc-timeline | `Track::name()`, `Edit::RenameTrack` | 6 | track names |
| fc-catalog | `CatalogEntry::location()` from the ISO 6709 tag (built) | 2.5 | coordinates helper only |
| fc-playback / fc-gpu-d3d11 | title, transition and opacity compositing in the viewer (already in `TODO.md`) | 1, 2, 3 | seeing results in the viewer; the UI ships before it |
| fc-playback | mixer gain envelopes and crossfades (already in `TODO.md`) | 3 | hearing gain and fades |
| fc-playback | rates other than 1× and reverse (already in `TODO.md`) | 5.1 | fast and reverse shuttle |
| fc-playback | the fallback reason in `Shown` (built, as is `PlaybackHealth::dropping`) | 5.3 | one row of the degrade table |
| fc-app + fc-render + fc-gpu-d3d11 | `VideoSurface::set_guides` (built) | 2.4 | safe-area guides |
| fc-app + fc-playback + fc-gpu-d3d11 | two frames side by side: `show_pair` (built) | 4.3 | two-up |
| fc-export | `ExportContext::share` (`ExportShare`) | 7.3 | re-budgeting on power change and beside playback |
| fc-app | `TextInput`, `ValueField`, `Menu`, `Notice`, `TimelineSelection`, recovery sidecar and `list_recoveries` | throughout | built in chunk 1 and 12 |

Changes to `fc-timeline` are shared contracts: per `AGENTS.md`, each lands with its tests and every caller in the same change.

---

## 12. Build order

Each chunk is one task for one agent, testable on its own. "Test" lists what `cargo test -p fc-app` must cover; visual checks go through `scripts/screen.sh` only when the owner allows the screen. Chunks 1–3 unblock most others; after them, chunks marked ∥ can run in parallel if they stay in different files.

| # | Chunk | Contains | Test |
|---|---|---|---|
| 1 | **Shared pieces** | `TimelineSelection`, `Notice` with action, `edit_error_text`, theme tokens, icons, `Menu`, `TextInput`, `ValueField`, edit preview helper (clone-and-apply) | Selection survives and drops IDs across edits; every `EditError` in the table maps to its copy with names, not IDs; notice replaces and clears; `TextInput` commit, revert and IME composition; `ValueField` scrub is one value change on release |
| 2 | **Model edits** (fc-timeline) | `Project::preview`, `Edit::RippleTrim`, `Edit::Slip`, `Track::name` + `Edit::RenameTrack`, save format note | Model tests per edit: handles, transitions kept, linked tracks, locks, undo, old files load |
| 3 | **Generator clips on the timeline** | `clip_name` for generators, `clip_title` colors, swatch, `PlaceGenerator` commands, track choice rule | Name rules (first line, template name, color); the track chosen for a new title; new track when none is free |
| 4 ∥ | **Transition chips** | Drawing from `Track::transitions()`, states, select, delete, the "removed transitions" notice and on-open notice | Chip geometry from spans at several zooms; narrow tick below 9 px; notice text for 1 and n; dropped-on-open marks the file dirty |
| 5 | **Adding and editing transitions** | `Ctrl+T` targeting, short-handle fallback ladder, end drags with limits, inspector panel, alignment commands, cut context menu | The ladder: full, shortened, start-at-cut, end-at-cut, refused, each with its exact notice; drag clamps at the handle; centered drag steps 2 frames; linked sound gets the same transition; locked linked track copy |
| 6 ∥ | **Track headers** | 164 px header, ID + name, focus track, rename, menu, add and delete with notice, commands | Focus follows selection and `Ctrl+↑/↓`; rename commit, cancel, clear; delete notice counts clips; last track can't be deleted |
| 7 ∥ | **Levels in the inspector** | Composite section, Audio tab, linked audio targeting, batch for several clips, disabled rows, gain keys, fade commands | Slider drag is one undo step; fade clamp; `Mixed`; edge with a transition disables its row; `fade in to playhead` math |
| 8 | **Waveforms** | `WaveformService` in `Library`, requests by visibility, image cache, drawing, states, toggle, power and health hooks | Cache key changes exactly when it should; no recompute on a playhead-only redraw (count renders); gain and fade scale columns; clipping columns marked; background requests don't run on the battery profile |
| 9 | **Trim modes and drag loop** | Mode switch, zones, `Roll`/`RippleTrim` drags through preview, limits, snap targets and snap line, viewer readouts, one-up picture | Zone hit-testing at a cut (5/7/5) and at free edges; fade handle priority; drag stops at the last valid delta and reports the reason; ripple preview moves later clips; snap line target; `Esc` cancels with no undo step |
| 10 | **Keyboard trims** | `V`, `U`, nudges by selection and mode, trim and ripple to playhead | Each nudge row of the table; one undo step each; limit does nothing and reports |
| 11 ∥ | **Title editor** | Title tab, template switch rule, text commit and live preview, color, align, box, shadow, margins, fades, date fill, refill | Template switch keeps text and color and swaps backing/shadow; one `SetGenerator` per committed field; date format; UTC helper; refill overwrites only untouched lines; newer-version title is read-only |
| 12 ∥ | **Recovery** | Sidecar on autosave, `list_recoveries`, stale purge, bar, restore, discard with undo, `Don't Save` deletes the copy | Listing with stale, unreadable and never-saved copies; restore points the file at the original and marks it dirty; discard renames and undo restores; purge of `.discarded` |
| 13 | **Deliver** | Range, destination, inline checks, footer by power state, queue model and rows, `ExportHandle` wiring, power transitions, status item, notices, quit prompt | Queue state machine driven by fake `ExportEvent`s for every row state; unique-name rule; checks disable the buttons; battery → plugged starts waiting jobs in order; progress repaint rate |
| 14 ∥ | **Transport** | Rate chip, sound-off mark, health wiring and indicator, playhead snapping, scrub auto-scroll, timecode entry | Chip text per rate; health change notifies once; indicator copy uses `render_size`; timecode parser (`1:02:03:04`, `12:00`, `+12`) |
| 15 | **Fade handles and badges** | On-clip handles, ramps, readout, gain and opacity badges | Handle position from fade length; clamp against the other fade; title clips write `TitleSpec` fades, others `Opacity`/`Gain`; hidden on edges with transitions |
| 16 | **Toolbox** | `[ Media | Toolbox ]`, rows, keyboard, drag onto cuts and lanes, new-track strip | Drop targets within 12 px of a cut; drop on a lane places at the snapped time; `Enter` equals the command |
| 17 | **Engine-backed extras** (after the engine round) | Safe-area guides (`set_guides`), two-up (`show_pair`), slip drag in Trim mode | Guide rectangles from `SafeArea` and `layout`; guides hidden while playing; pair times for roll and slip |

Suggested first wave: 1, then 2 and 3 together, then 4, 6, 7, 11 and 12 in parallel.

---

## 13. Copying and pasting — **must**

The keys work in the `EDITOR` context, so in a text field `Ctrl+C`, `Ctrl+X` and `Ctrl+V` stay the field's own. None of them needs `AltGr` or a bracket, which an Italian keyboard can't type with `Ctrl`. What was copied is kept by Framecut itself, not on the system clipboard, and stays when another project is opened. Undo names what was done: `Undo Cut`, `Undo Paste`, `Undo Duplicate`, `Undo Paste grade`, `Undo Reset grade`.

### 13.1 A grade

Code: `fc-app/src/grade_copy.rs`. `Alt+C` and `Alt+V`, as Resolve pastes attributes.

- **Copy** takes the whole grade (balance, look, LUT, and fields a newer Framecut added) of the clip the Color inspector shows: the first selected video clip, else on the Color page the shot under the playhead. Not the input profile: it says how a file was recorded and belongs to the media.
- **Paste** and **Reset** change every selected video clip as one undo step, or that one shot when none is selected. The pasted grade replaces the clip's own; its other effects stay.
- The strip selects several shots as the media browser does: `Ctrl`-click adds or removes one, `Shift`-click takes every shot up to it. The shot being graded keeps its accent frame, the others get it at 55 %, and the header counts them (`· 5 selected`). A plain click goes to one shot again. A window too low for the viewer, the strip and the timeline shows no strip: the timeline has the same shots, and the picture being graded needs the height.
- Right-click on a clip or on a shot: **Copy grade**, **Paste grade**, **Reset grade**. A row that can do nothing is disabled and its tooltip says why.

Copy: `Copied the grade of {Coast}` · `Pasted the grade of {Coast} onto {4 clips}` with `Undo` · `Reset the grade of {Market}`. When nothing changes, why: `{Market} already has this grade`, `{Market} has no grade to copy`, `Only video clips have a grade, not titles, colors or sound`, `{V1} is locked. Unlock to change its grades`. Clips on a locked track stay as they are while the others change, and the message ends with `; {V1} is locked and left as before`.

### 13.2 Clips

Code: `fc-app/src/clip_copy.rs`; the edit is `Edit::Paste` with a `Clipping` in `fc-timeline`.

- **Copy** takes the selected clips, with linked selection on also their partners, and everything they carry: source range, speed, opacity, levels, fades, grade, title, the links among them and the transitions between two of them that meet. Also from a locked track. **Cut** then deletes them and leaves a gap; when that is refused, what was copied before stays.
- **Paste** starts at the playhead over what is there, like `F10`; `Ctrl+Shift+V` pushes later clips right, like `F9`. The clips keep their distances, and what lies under the gaps between them stays. The playhead goes to the end of them, so pasting again continues there. After `End`, or when the timeline got shorter under the playhead (an undo, a cut), a paste goes behind the last frame, not onto it; so do `F9` and `F10`.
- **Tracks.** Each clip goes to the track it came from. If one of those is locked, all of its kind move together to the first tracks that are open, above before below, and sound follows its picture to the track of the same number if that is open. Tracks that don't exist are added. If every video or audio track is locked, the paste is refused.
- **Duplicate** puts the selection right after itself on its own tracks, in place if there is room, else pushing later clips right. It leaves what was copied alone.
- **Another project.** The clips play that project's own source where it is the same file: at the same path unless it is known to be another file, or with the same content. Other sources are added to the media browser as they were known and are read as when a project opens, so a missing one can be relinked. They stay after an undo, as imported ones do.
- **Frame rate.** Shots pasted onto a timeline without any set its rate, unless the user chose one, as any first shot does. A timeline that keeps another rate refuses them, since their cuts lie between its frames. Titles, colors and sound move to its nearest frames.

Copy: `Copied {Arrival}` · `Cut {3 clips}` · `Pasted {Arrival} over {Market}` · `Inserted {Arrival}` · `Pasted {Arrival} on V2 and A2, since V1 is locked` · `Pasted {2 clips} on new track V3` · `Duplicated {Arrival} and moved later clips right`, each edit with `Undo`. A picture and its sound count as one clip.
