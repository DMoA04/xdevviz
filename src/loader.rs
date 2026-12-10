//! Finding the OpenXR loader at run time.
//!
//! The loader is opened with `dlopen` when xdevviz starts, not linked at build
//! time, so building needs no OpenXR packages installed (CI included). Most
//! distros ship the unversioned `libopenxr_loader.so` only in their -dev
//! package, so the versioned name is tried too.

use anyhow::{Context, Result};
use openxr as xr;

/// The OpenXR loader, opened by name from the usual library paths.
pub fn entry() -> Result<xr::Entry> {
    // SAFETY: loading the Khronos loader runs its library constructors, which
    // is what every OpenXR app does; nothing else is loaded under these names.
    unsafe {
        xr::Entry::load()
            .or_else(|_| xr::Entry::load_from(std::path::Path::new("libopenxr_loader.so.1")))
    }
    .context("loading the OpenXR loader (libopenxr_loader.so); is it installed?")
}
