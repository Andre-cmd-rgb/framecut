//! What the viewer and the offscreen sink share: the device they draw on now, and the
//! listener that hears when frame plans must be bound again.

use std::sync::{Arc, Mutex};

use fc_media::VideoFrame;
use fc_playback::plan::FramePlan;

use crate::D3d11Device;
use crate::assets::Assets;
use crate::composite::prepare;
use crate::renderer::{RenderError, Renderer};

/// One device generation: a sink's device and its renderer's LUT and title textures, for
/// other threads to upload to while the renderer draws. Replaced when the device is lost.
#[derive(Clone)]
pub(crate) struct Gpu {
    pub device: Arc<D3d11Device>,
    assets: Arc<Assets>,
}

impl Gpu {
    pub(crate) fn of(renderer: &Renderer) -> Gpu {
        Gpu {
            device: Arc::clone(renderer.device()),
            assets: Arc::clone(&renderer.assets),
        }
    }

    /// What the sinks' `prepare_plan` does (see [`crate::Viewer::prepare_plan`]).
    pub(crate) fn prepare_plan(&self, plan: &FramePlan<'_>) -> Result<(), RenderError> {
        if plan.target.device != self.device.id() {
            return Err(RenderError::TargetChanged);
        }
        prepare(&self.device, &self.assets, plan).map_err(|e| self.device.classify(e))
    }

    /// Hands the decoder's queued work to the GPU from the decode thread. Decoders share the
    /// immediate context, so otherwise the present thread's flush (or `Present`) submits it,
    /// against its deadline. Software frames left nothing queued.
    pub(crate) fn prepare_frame(&self, frame: &VideoFrame) {
        if frame.is_gpu() {
            // SAFETY: submitting recorded work on the device's immediate context.
            unsafe { self.device.context.Flush() };
        }
    }
}

type Listener = Arc<dyn Fn() + Send + Sync>;

/// Who to tell that plans must be bound for the sink's new target and shown.
#[derive(Default)]
pub(crate) struct TargetListener(Mutex<Option<Listener>>);

impl TargetListener {
    pub(crate) fn set(&self, listener: impl Fn() + Send + Sync + 'static) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(listener));
    }

    /// Calls it, if there is one. The caller holds none of the sink's locks: the listener may
    /// ask for the target.
    pub(crate) fn notify(&self) {
        let listener = self.0.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(listener) = listener {
            listener();
        }
    }
}
