//! What the `scrub` script draws on, and what it notes about it: the offscreen Direct3D 11
//! sink on Windows. Elsewhere there is no renderer yet, so a sink that draws nothing: the
//! engine and the decoders (in software) are measured all the same, without the few
//! milliseconds a picture takes to upload and draw.

use std::sync::{Arc, Mutex};
use std::time::Instant;

use fc_core::Time;
use fc_media::GpuDevice;
use fc_playback::plan::{FramePlan, Target};
use fc_playback::{PreviewQuality, SinkError, SinkPresent, VideoSink};
use fc_render::OutputEncoding;

/// The sink of a run and the device behind it.
pub struct Screen {
    pub sink: Arc<dyn VideoSink>,
    pub adapter: String,
    #[cfg(windows)]
    device: Arc<fc_gpu_d3d11::D3d11Device>,
}

#[cfg(windows)]
impl Screen {
    pub fn open(size: (u32, u32)) -> Result<Screen, String> {
        use fc_gpu_d3d11::{AdapterPreference, D3d11Device, OffscreenSink};
        let device = D3d11Device::new(AdapterPreference::MinimumPower)
            .map_err(|e| format!("Direct3D 11: {e}"))?;
        Ok(Screen {
            sink: OffscreenSink::new(device.clone(), size).map_err(|e| e.to_string())?,
            adapter: device.adapter_name().to_string(),
            device,
        })
    }

    /// Fails once the graphics device was lost: what was measured with it means nothing.
    pub fn held(&self) -> Result<(), String> {
        crate::run::device_held(&self.device)
    }
}

/// Process CPU time, where the platform tells.
#[cfg(windows)]
pub fn cpu_seconds() -> Option<f64> {
    Some(crate::run::cpu_seconds())
}

#[cfg(not(windows))]
impl Screen {
    pub fn open(size: (u32, u32)) -> Result<Screen, String> {
        Ok(Screen {
            sink: Arc::new(DrawsNothing(size)),
            adapter: "none (nothing drawn)".into(),
        })
    }

    pub fn held(&self) -> Result<(), String> {
        Ok(())
    }
}

/// User and system time from `/proc/self/stat`, in the kernel's hundredths of a second.
#[cfg(not(windows))]
pub fn cpu_seconds() -> Option<f64> {
    let stat = std::fs::read_to_string("/proc/self/stat").ok()?;
    // The second field is the program's name in parentheses, which may hold spaces.
    let mut fields = stat.rsplit_once(')')?.1.split_whitespace().skip(11);
    let user: u64 = fields.next()?.parse().ok()?;
    let system: u64 = fields.next()?.parse().ok()?;
    Some((user + system) as f64 / 100.0)
}

/// A viewer of this size that takes pictures and draws none.
#[cfg(not(windows))]
struct DrawsNothing((u32, u32));

#[cfg(not(windows))]
impl VideoSink for DrawsNothing {
    fn target(&self, output: OutputEncoding) -> Target {
        Target {
            width: self.0.0,
            height: self.0.1,
            finish: fc_render::Finish {
                output,
                dither_bits: Some(8),
            },
            matte: [0.0; 3],
            device: 0,
            surface: 0,
        }
    }
    fn show_plan(&self, _: &FramePlan<'_>) -> Result<SinkPresent, SinkError> {
        Ok(SinkPresent::default())
    }
    fn show_gap(&self) -> Result<SinkPresent, SinkError> {
        Ok(SinkPresent::default())
    }
}

/// A picture the sink was given: when, the timeline frame it was drawn for and the topmost
/// file's presentation time (`None` for a gap).
#[derive(Debug, Clone, Copy)]
pub struct Drawn {
    pub at: Instant,
    pub index: i64,
    pub pts: Option<Time>,
}

/// Passes every call on and notes the pictures drawn.
pub struct Recorder {
    inner: Arc<dyn VideoSink>,
    drawn: Mutex<Vec<Drawn>>,
}

impl Recorder {
    pub fn new(inner: Arc<dyn VideoSink>) -> Arc<Recorder> {
        Arc::new(Recorder {
            inner,
            drawn: Mutex::new(Vec::new()),
        })
    }

    /// The pictures drawn since the last call.
    pub fn take(&self) -> Vec<Drawn> {
        std::mem::take(&mut self.drawn.lock().unwrap())
    }
}

impl VideoSink for Recorder {
    fn device(&self) -> Option<Arc<dyn GpuDevice>> {
        self.inner.device()
    }
    fn target(&self, output: OutputEncoding) -> Target {
        self.inner.target(output)
    }
    fn prepare_plan(&self, plan: &FramePlan<'_>) -> Result<(), SinkError> {
        self.inner.prepare_plan(plan)
    }
    fn show_plan(&self, plan: &FramePlan<'_>) -> Result<SinkPresent, SinkError> {
        let present = self.inner.show_plan(plan)?;
        self.drawn.lock().unwrap().push(Drawn {
            at: Instant::now(),
            index: plan.slot.index,
            pts: plan.top_picture().map(|p| p.actual_pts),
        });
        Ok(present)
    }
    fn show_gap(&self) -> Result<SinkPresent, SinkError> {
        self.inner.show_gap()
    }
    fn set_preview_quality(&self, quality: PreviewQuality, redraw: bool) -> bool {
        self.inner.set_preview_quality(quality, redraw)
    }
    fn on_target_change(&self, listener: Arc<dyn Fn() + Send + Sync>) {
        self.inner.on_target_change(listener)
    }
}
