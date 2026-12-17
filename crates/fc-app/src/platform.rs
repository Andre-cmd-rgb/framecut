//! The platform presentation adapter, chosen once at startup. This is the only module of the
//! app that names a platform: Windows presents through Direct3D 11, other platforms keep the
//! stub surface (and the placeholder transport) until their adapter exists.

use crate::viewer::VideoSurfaceFactory;

/// The video surface factory for this platform.
#[cfg(windows)]
pub const VIDEO_SURFACE: VideoSurfaceFactory = d3d11::surface;
#[cfg(not(windows))]
pub const VIDEO_SURFACE: VideoSurfaceFactory = crate::viewer::stub_surface;

#[cfg(windows)]
mod d3d11 {
    use std::sync::Arc;

    use fc_gpu_d3d11::{AdapterPreference, D3d11Device, Viewer};
    use fc_playback::VideoSink;
    use fc_power::{GpuPreference, PowerProfile};
    use fc_render::RenderLook;
    use raw_window_handle::RawWindowHandle;

    use crate::viewer::{Latest, StubSurface, VideoSurface};

    /// Integrated by default in every profile. Playback is not a job that measurably benefits
    /// from a discrete GPU, and switching adapters live is a later optimization.
    pub(super) fn adapter_preference(gpu: GpuPreference) -> AdapterPreference {
        match gpu {
            GpuPreference::Integrated | GpuPreference::DiscreteWhenBeneficial => {
                AdapterPreference::MinimumPower
            }
        }
    }

    /// One Direct3D 11 device for the viewer and the hardware decoders, so decoded surfaces are
    /// drawn without copies, and the viewer's child window over the GPUI window.
    pub(super) fn surface(window: RawWindowHandle, power: &PowerProfile) -> Box<dyn VideoSurface> {
        let RawWindowHandle::Win32(handle) = window else {
            eprintln!("framecut: not a Win32 window; video surface disabled");
            return Box::new(StubSurface);
        };
        let device = match D3d11Device::new(adapter_preference(power.gpu)) {
            Ok(d) => d,
            Err(e) => {
                eprintln!("framecut: no Direct3D 11 device ({e}); video surface disabled");
                return Box::new(StubSurface);
            }
        };
        match Viewer::new(Arc::clone(&device), handle.hwnd.get()) {
            Ok(viewer) => Box::new(D3d11Surface::new(viewer)),
            Err(e) => {
                eprintln!("framecut: cannot create the viewer ({e}); video surface disabled");
                Box::new(StubSurface)
            }
        }
    }

    struct D3d11Surface {
        viewer: Arc<Viewer>,
        regrades: Latest<RenderLook>,
    }

    impl D3d11Surface {
        fn new(viewer: Arc<Viewer>) -> D3d11Surface {
            let target = Arc::clone(&viewer);
            let regrades = Latest::new("framecut-regrade", move |look| {
                if let Err(e) = target.regrade(look) {
                    eprintln!("framecut: regrade failed: {e}");
                }
            });
            D3d11Surface { viewer, regrades }
        }
    }

    impl VideoSurface for D3d11Surface {
        fn set_bounds(&self, x: i32, y: i32, width: u32, height: u32) {
            self.viewer.set_bounds(x, y, width, height);
        }

        fn set_visible(&self, visible: bool) {
            self.viewer.set_visible(visible);
        }

        fn sink(&self) -> Option<Arc<dyn VideoSink>> {
            Some(Arc::clone(&self.viewer) as Arc<dyn VideoSink>)
        }

        fn regrade(&self, look: RenderLook) {
            self.regrades.submit(look);
        }

        fn adapter_name(&self) -> Option<String> {
            Some(self.viewer.device().adapter_name().to_string())
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use fc_gpu_d3d11::AdapterPreference;
    use fc_power::GpuPreference;

    #[test]
    fn integrated_gpu_in_every_profile() {
        for gpu in [
            GpuPreference::Integrated,
            GpuPreference::DiscreteWhenBeneficial,
        ] {
            assert_eq!(
                super::d3d11::adapter_preference(gpu),
                AdapterPreference::MinimumPower
            );
        }
    }
}
