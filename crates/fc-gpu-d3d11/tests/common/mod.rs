//! The device every GPU test starts with, and one way to say what was skipped.

use std::fmt::Display;
use std::sync::Arc;

use fc_gpu_d3d11::{AdapterPreference, D3d11Device};

/// The machine's Direct3D 11 device. A machine without a GPU has WARP, Windows' CPU
/// rasterizer, as its adapter, and these tests run on it.
pub fn device() -> Option<Arc<D3d11Device>> {
    opened(D3d11Device::new(AdapterPreference::MinimumPower))
}

/// `made`, or `None` with a note on what is skipped. With `FRAMECUT_REQUIRE_D3D11=1` (CI's
/// Windows jobs) a missing device fails the test instead, so a runner that lost its adapter
/// can't pass by testing nothing.
pub fn opened(made: windows::core::Result<Arc<D3d11Device>>) -> Option<Arc<D3d11Device>> {
    match made {
        Ok(d) => {
            eprintln!("adapter: {}", d.adapter_name());
            Some(d)
        }
        Err(e) => {
            assert!(
                std::env::var_os("FRAMECUT_REQUIRE_D3D11").is_none_or(|v| v != "1"),
                "FRAMECUT_REQUIRE_D3D11=1, but there is no Direct3D 11 device: {e}"
            );
            skipped(format_args!("the whole test: no Direct3D 11 device ({e})"));
            None
        }
    }
}

/// Says what this test didn't check. CI shows it for passing tests too (`.config/nextest.toml`).
pub fn skipped(what: impl Display) {
    let test = std::thread::current();
    eprintln!("SKIPPED in {}: {what}", test.name().unwrap_or("?"));
}
