//! "What XrTime is it right now?"
//!
//! A normal OpenXR app gets its timestamps from `xrWaitFrame`
//! (`predictedDisplayTime`). The milestone-1 probe is headless and has no frame
//! loop, so it asks the runtime to convert the current CLOCK_MONOTONIC time
//! into an XrTime via XR_KHR_convert_timespec_time. Monado's internal clock is
//! CLOCK_MONOTONIC, so this is a cheap, exact conversion.
//!
//! The overlay (milestone 2+) will use the predicted display time instead,
//! which is what you want for rendering: poses extrapolated to the moment
//! photons hit your eyes.

use anyhow::{anyhow, bail, Result};
use openxr as xr;

pub fn now(instance: &xr::Instance) -> Result<xr::Time> {
    let ext = instance
        .exts()
        .khr_convert_timespec_time
        .as_ref()
        .ok_or_else(|| anyhow!("XR_KHR_convert_timespec_time not enabled"))?;

    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: valid out-pointer, CLOCK_MONOTONIC always exists on Linux.
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) } != 0 {
        bail!("clock_gettime(CLOCK_MONOTONIC) failed");
    }

    let mut t = xr::Time::from_nanos(0);
    // SAFETY: function pointer was loaded by the openxr crate for this instance.
    let r = unsafe { (ext.convert_timespec_time_to_time)(instance.as_raw(), &ts, &mut t) };
    if r.into_raw() < 0 {
        bail!("xrConvertTimespecTimeToTimeKHR failed: {r:?}");
    }
    Ok(t)
}
