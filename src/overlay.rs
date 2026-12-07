//! Creating an OpenXR *overlay* session (XR_EXTX_overlay).
//!
//! A normal OpenXR session is the "main" app: there's one at a time, and it
//! owns the view. An overlay session instead adds its composition layers on
//! top of whatever main app is running (or on top of nothing). That's how
//! WayVR draws desktop panels over games, and it's what xdevviz needs.
//!
//! The `openxr` crate's `create_session` has no way to add extra structs to
//! the `XrSessionCreateInfo` chain, so we build the chain ourselves and call
//! the raw `xrCreateSession`, then hand the handle back to the crate with
//! `Session::from_raw`. (WayVR does the same; this is our own code, written
//! from the OpenXR spec and openxr-sys types.)
//!
//! Verified in Monado (ipc_server_process.c, comp_multi_system.c):
//! * overlay sessions are always visible and focused, with or without a main
//!   app, so the frame loop never idles waiting for VISIBLE;
//! * `sessionLayersPlacement` becomes the client's z-order, and overlay
//!   clients are composited in ascending z-order: lower draws first, i.e.
//!   *below*.

use std::ptr;

use anyhow::{bail, Result};
use openxr as xr;
use xr::sys;

/// Above WayVR (which uses 5), so devices are always visible: also in
/// WayVR's own space, where its opaque skybox would hide anything below it.
/// The trade-off is that devices draw over WayVR's panels; `--placement 4`
/// puts them underneath instead.
pub const DEFAULT_PLACEMENT: u32 = 6;

/// # Safety
/// `info` must describe a valid Vulkan instance/device created through this
/// XR instance (see `gfx::Gpu`), which must outlive the session.
pub unsafe fn create_session(
    instance: &xr::Instance,
    system: xr::SystemId,
    info: &xr::vulkan::SessionCreateInfo,
    placement: u32,
) -> Result<(
    xr::Session<xr::Vulkan>,
    xr::FrameWaiter,
    xr::FrameStream<xr::Vulkan>,
)> {
    // Chain: SessionCreateInfo -> GraphicsBindingVulkanKHR -> SessionCreateInfoOverlayEXTX
    let overlay = sys::SessionCreateInfoOverlayEXTX {
        ty: sys::SessionCreateInfoOverlayEXTX::TYPE,
        next: ptr::null(),
        create_flags: sys::OverlaySessionCreateFlagsEXTX::EMPTY,
        session_layers_placement: placement,
    };
    let binding = sys::GraphicsBindingVulkanKHR {
        ty: sys::GraphicsBindingVulkanKHR::TYPE,
        next: (&overlay as *const sys::SessionCreateInfoOverlayEXTX).cast(),
        instance: info.instance,
        physical_device: info.physical_device,
        device: info.device,
        queue_family_index: info.queue_family_index,
        queue_index: info.queue_index,
    };
    let create_info = sys::SessionCreateInfo {
        ty: sys::SessionCreateInfo::TYPE,
        next: (&binding as *const sys::GraphicsBindingVulkanKHR).cast(),
        create_flags: sys::SessionCreateFlags::EMPTY,
        system_id: system,
    };
    let mut handle = <sys::Session as sys::Handle>::NULL;
    // SAFETY: the chain above lives until the call returns; handles are valid
    // per this function's contract.
    let r = unsafe { (instance.fp().create_session)(instance.as_raw(), &create_info, &mut handle) };
    if r.into_raw() < 0 {
        bail!("xrCreateSession (overlay, placement {placement}) failed: {r:?}");
    }
    // SAFETY: fresh Vulkan session handle from this instance, not in a frame.
    Ok(unsafe { xr::Session::from_raw(instance.clone(), handle, Box::new(())) })
}
