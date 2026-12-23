//! Frame evaluation: the timeline's layers at one frame, pruned to what reaches the picture.

use fc_core::Time;
use fc_timeline::{ClipLayer, ClipSource, LayerContent, VideoLayer};

use super::program::ClipKind;
use super::{Blend, Input, Layer, Mix, PicIx, PictureState, Program, Request, Side, Slot};

/// Fills slots from one program on one thread. Borrows the program's immutable sequence and
/// keeps the timeline query's layer list between frames, so a warm evaluator allocates
/// nothing.
#[derive(Debug)]
pub struct Evaluator<'p> {
    program: &'p Program,
    layers: Vec<VideoLayer<'p>>,
}

impl<'p> Evaluator<'p> {
    pub fn new(program: &'p Program) -> Evaluator<'p> {
        Evaluator {
            program,
            layers: Vec::with_capacity(program.video_tracks().max(1)),
        }
    }

    pub fn program(&self) -> &'p Program {
        self.program
    }

    /// Fills `slot` with frame `index` at `rate.time_of_frame(index)`, top layer first:
    ///
    /// 1. The timeline's layers ([`fc_timeline::Sequence::composite_into`]), both sides of a
    ///    transition as one layer, with source times (handles included), opacities (fades
    ///    included, times a title's own fade), weights, progress, turn and dip color copied.
    /// 2. A side of zero weight or zero opacity is [`Input::Inactive`]; the weights stay, a
    ///    dip's color needs them. A layer where neither side nor the color contributes is
    ///    left out.
    /// 3. Evaluation stops after a layer that covers the frame ([`Layer::opaque`]).
    /// 4. Each active file side gets a request; sides asking for the same picture (same media
    ///    and source time) share one.
    ///
    /// Requests are unresolved: [`super::Sources::resolve_slot`] sets their wanted times.
    pub fn evaluate_into(&mut self, index: i64, epoch: u64, slot: &mut Slot) {
        let program = self.program;
        let time = program.frame_rate().time_of_frame(index);
        slot.reset(program.id(), epoch, index, time);
        program.sequence().composite_into(time, &mut self.layers);
        for vl in &self.layers {
            let (mut a, mut b, mix) = match &vl.content {
                LayerContent::Clip(c) => (side(program, c, time), None, Mix::Single),
                LayerContent::Transition(t) => {
                    let (wa, wb) = t.weights();
                    (
                        side(program, &t.outgoing, time),
                        Some(side(program, &t.incoming, time)),
                        Mix::Join {
                            id: t.transition,
                            progress: t.progress,
                            turn: t.turn,
                            weights: [wa, wb],
                            dip_rgb: t.kind.dip_color(),
                        },
                    )
                }
            };
            let [wa, wb] = mix.weights();
            prune(&mut a, wa);
            if let Some(b) = &mut b {
                prune(b, wb);
            }
            let active = a.input.is_active() || b.is_some_and(|b| b.input.is_active());
            if !active && !positive(mix.dip_weight()) {
                continue;
            }
            let covers =
                vl.opaque || (covering(&a, wa) && b.as_ref().is_none_or(|b| covering(b, wb)));
            request(slot, &mut a, false);
            if let Some(b) = &mut b {
                request(slot, b, true);
            }
            slot.layers.push(Layer {
                track: vl.track,
                blend: Blend::Over,
                opaque: covers,
                a,
                b,
                mix,
            });
            if covers {
                break;
            }
        }
    }
}

/// A clip as the program draws it, before pruning.
fn side(program: &Program, c: &ClipLayer<'_>, time: Time) -> Side {
    let (input, opacity) = match (c.source, program.clip_kind(c.clip)) {
        (ClipSource::Media(media), Some(ClipKind::File { run, look })) => (
            Input::File {
                media,
                run: program.run_at(*run).id,
                wanted_pts: c.source_time,
                picture: PicIx(u16::MAX),
                look: *look,
            },
            c.opacity,
        ),
        (
            ClipSource::Generator(_),
            Some(ClipKind::Title {
                title,
                fades,
                start,
                duration,
                ..
            }),
        ) => (
            Input::Title(*title),
            c.opacity * fades.opacity_at(time - *start, *duration),
        ),
        (ClipSource::Generator(_), Some(ClipKind::Solid(rgb))) => (Input::Solid(*rgb), c.opacity),
        _ => (Input::Inactive, c.opacity),
    };
    Side {
        clip: c.clip,
        source_time: c.source_time,
        speed: c.speed,
        opacity,
        input,
    }
}

/// Makes a side that contributes nothing inactive. NaN counts as zero.
fn prune(side: &mut Side, weight: f32) {
    if !positive(weight) || !positive(side.opacity) {
        side.input = Input::Inactive;
    }
}

/// Whether a side leaves nothing below showing through where it has weight: no weight, or a
/// full-opacity file or solid. Over a dip's color the remaining weight is the opaque color.
fn covering(side: &Side, weight: f32) -> bool {
    !positive(weight)
        || (side.opacity >= 1.0 && matches!(side.input, Input::File { .. } | Input::Solid(_)))
}

/// Points an active file side at its request, adding one unless an identical picture is
/// already asked for. An incoming side takes over a shared request, so the cursor that
/// continues after the transition is the one that decodes.
fn request(slot: &mut Slot, side: &mut Side, incoming: bool) {
    let (clip, source_time) = (side.clip, side.source_time);
    let Input::File {
        media,
        run,
        picture,
        ..
    } = &mut side.input
    else {
        return;
    };
    let found = slot
        .requests
        .iter()
        .position(|r| r.media == *media && r.source_time == source_time);
    let ix = match found {
        Some(i) => {
            if incoming {
                slot.requests[i].run = *run;
                slot.requests[i].clip = clip;
            }
            i
        }
        None => {
            slot.requests.push(Request {
                run: *run,
                clip,
                media: *media,
                source_time,
                source: None,
                wanted_pts: source_time,
            });
            slot.pictures.push(PictureState::Pending);
            slot.requests.len() - 1
        }
    };
    *picture = PicIx(ix as u16);
}

/// Above zero; NaN is not.
fn positive(v: f32) -> bool {
    v > 0.0
}
