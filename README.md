<img src="assets/framecut.png" width="104" alt="Framecut icon">

# Framecut

**Always efficient. Faster when plugged in.**

Framecut is a video editor that gives you real control without a maze of menus. It follows DaVinci Resolve's workflow at a much smaller scope, with the fast, minimal feel of Zed. Windows comes first, and nothing in the design ties it to Windows: macOS and Linux ports should mean adding platform adapters, not rewriting the editor.

Framecut does only the work that's needed, on battery and plugged in. Plugged in, the same work simply finishes faster because the processor and GPU have more power to spend, and thumbnails and waveforms are made ahead in the background. It never burns energy just because it can.

The core idea is extensibility. Each new camera, format, color profile, hardware fast path or platform is a small, separate addition, not a change to the editor.

**Current status** (December 2026) — No release yet. The Windows app makes a whole film: import, cut, dissolves, titles, levels, a grade per shot, recovery, relinking and export. What is left before a first release is mostly checking it on real hardware; [TODO.md](TODO.md) lists it. Planned below but not built: a look all shots share, changing a clip's speed, and making proxies for footage without them. See the [implementation plan](PLAN.md) for milestones and performance tests, the [architecture](ARCHITECTURE.md) for module boundaries and extension points, and [AGENTS.md](AGENTS.md) for how to build and test.

![Framecut's Edit page, with synthetic test footage](previews/edit.png)

## What matters most

1. **Steady playback.** Deliver every timeline frame at 24 or 60 fps with synchronized sound, on battery and plugged in. Check frame pacing through cuts and transitions. Average fps alone can hide a hitch.
2. **Efficient everywhere.** Spend energy only on work that matters, in both power states. On battery, focus on the shot under the playhead. Plugged in, the same pipeline runs faster and may also fill caches in the background, but never wastes work. Switch live when the power source changes.
3. **Responsive editing.** Scrub, trim, adjust a grade and undo without waiting for indexing, thumbnails, cache generation or saves.
4. **Easy to extend.** Add a camera, codec, container, color profile, export preset or GPU-specific fast path without touching the timeline, saved projects or the UI.
5. **Trustworthy color.** Bring every source into one scene-linear working space through its input profile. Preserve log latitude through exposure and white balance. Finish in SDR Rec.709 first. Make it easy to check a grade against the original.
6. **Control without clutter.** Reach every action from the keyboard and a command palette. Keep panels compact. Don't hide a common action behind nested menus.
7. **Room for a real film.** Start with a simple cut. Add B-roll, titles, music, natural sound and overlapping clips as the story grows.

## Hardware

| Level | What it means |
|---|---|
| **Reference** | Ryzen 7 PRO 7840U with Radeon 780M and about 15 GB of usable shared system memory. Every release must play, grade and export perfectly here, on battery and plugged in. |
| **Works** | Any 64-bit Windows 11 PC with a Direct3D 12 GPU, laptop or desktop. Framecut probes what the machine can do and falls back to software decoding where needed. No code assumes a laptop, a battery or a GPU vendor. |
| **Tuned** | Vendor-specific decoders, encoders or settings for NVIDIA, Intel or AMD, added as separate providers when someone needs them. |
| **Ports** | macOS and Linux are not built yet. Platform code stays in small adapter crates, so a port adds a power reader, a hardware-decode import path, presentation and packaging. |

A desktop is simply a machine that is always plugged in.

## The workflow

Follow Resolve's pages at a smaller scale: **Media → Edit → Color → Deliver**. Keep the playhead and selection in place when switching pages.

- **Full edit** — Drop a folder, browse clips by recording day, mark ranges, append them to the timeline and cut to music. Set a common look, balance each shot, add titles and transitions, then queue the export.
- **One shot** — Drop a clip, append it and go to Color. Balance the shot, try a look, compare and export the selected range. More clips can follow in the same project.

Both work fully offline.

## The workspace

Use the compact, squared-off feel of Zed. Thin dividers, flat neutral panels and one accent color keep the footage prominent. Put a collapsible media browser on the left, the viewer in the center, the inspector on the right and a resizable multitrack timeline below.

~~~text
┌────────────────┬───────────────────────────────────┬─────────────────┐
│ MEDIA          │               VIEWER              │ INSPECTOR       │
│ Recording days │                                   │ Cut    Color    │
│ Thumbnails     │           Selected shot           │ Audio  Title    │
│ Marked ranges  │                                   │                 │
│                │  Camera proxy     24 fps     SDR  │ Waveform        │
├────────────────┴───────────────────────────────────┴─────────────────┤
│ Titles   │      [ Place and date ]                                   │
│ B-roll   │                    [ Street ]         [ Sunset ]          │
│ Picture  │[ Arrival     ][ Market          ][ Coast               ]  │
│ Sound    │[ Arrival     ][ Market          ][ Coast               ]  │
│ Music    │       [ Music                                        ]    │
└──────────────────────────────────────────────────────────────────────┘
~~~

Use **I / O** to mark a range, **E** to append, **S** to split, **Space** to play, **J / K / L** to shuttle and **← / →** to step. **Ctrl+C / X / V** copy, cut and paste clips, **Ctrl+D** duplicates them and **Alt+C / Alt+V** copy a grade from shot to shot. Drag clips from the media browser onto a track to place them there, with **Ctrl** to move later clips out of the way. Keep actions discoverable through tooltips and a command palette. Make each drag one undo step.

## Media and delivery

**First supported source** — iPhone 15 Pro footage from Blackmagic Camera: 4K HEVC 10-bit 4:2:2 in Apple Log, with matching 1080p camera proxies, recorded with the LUT off. Preview with the camera proxies and inspect originals on demand. Footage without camera proxies plays from the originals; making proxies for it comes later.

**Next sources** — Other phones and cameras recording H.264 or HEVC, then ProRes and other log profiles such as S-Log3, V-Log or D-Log. Each arrives as a provider or a profile file, not as an editor change.

**Frame rates** — A 60 fps project keeps 60 fps motion. A 24 fps project can use a 60 fps shot at real speed; at 40%, for smooth slow motion, once the app can change a clip's speed (playback and export can).

**Export** — Render from the originals to a 4K 10-bit HEVC master, a 1080p H.264 sharing copy or a ProRes 422 HQ master, all SDR Rec.709 with AAC audio. Use the GPU's hardware encoder when available. On battery, offer to queue the export until the machine is plugged in. Keep footage read-only and save edits in a separate project.

## Installation and distribution

On Windows, `Framecut-Setup-windows-x64.exe` installs Framecut for the current user without administrator rights: Start menu, `.framecut` files, and Add/Remove Programs with repair and uninstall. Updates replace only the program; projects, settings and caches stay. A launcher checks Framecut's files before starting it and explains a missing or wrong DLL instead of Windows' loader error. The same folder also ships as a zip. See [docs/installer.md](docs/installer.md). The package holds `framecut.exe` and the few FFmpeg DLLs it imports; other platforms will ship the same libraries in their native form. Framecut calls the libraries directly inside its own process. Editing and export work offline without a separate FFmpeg installation or launching `ffmpeg.exe` or `ffprobe.exe`.

Framecut is for personal use and friends first, with a possible public release on GitHub. Keep that option open: use an LGPL build of FFmpeg and choose an open-source license before the first public release.

Framecut is a standalone project. It does not depend on code, crates or tools from any other app.

[Windows icon](assets/framecut.ico) · [PNG artwork](assets/framecut.png) · [Editable vector](assets/framecut.svg) · Screenshots with synthetic test footage: [Media](previews/media.png), [Edit](previews/edit.png), [Color](previews/color.png), [Export](previews/export.png)
