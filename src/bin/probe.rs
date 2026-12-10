//! Milestone 1: headless probe.
//!
//! Creates an OpenXR instance on Monado with
//! * XR_MND_headless              - a session with no graphics and no compositor
//!   client, so it can't disturb WayVR or a game
//! * XR_KHR_convert_timespec_time - "now" as an XrTime, since there's no frame loop
//! * XR_MNDX_xdev_space           - Monado's raw device list + per-device spaces
//!
//! Then lists every xdev and prints live poses relative to STAGE (or LOCAL).

use std::fmt::Write as _;
use std::io::Write as _;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use clap::Parser;
use openxr as xr;
use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
use xdevviz::xdev::{self, XDevFns, XDevInfo, XDevList};

#[derive(Parser)]
#[command(
    version,
    about = "List Monado xdevs (XR_MNDX_xdev_space) and print their live poses"
)]
struct Args {
    /// Print the device list once and exit.
    #[arg(long)]
    list_only: bool,
    /// Pose refresh rate in Hz.
    #[arg(long, default_value_t = 10.0)]
    hz: f32,
    /// Append plain lines instead of redrawing the terminal (good for `| tee probe.log`).
    #[arg(long)]
    log: bool,
    /// Use the LOCAL reference space even if STAGE exists.
    #[arg(long)]
    local: bool,
}

struct Device {
    info: XDevInfo,
    /// Name shown in the pose table. Same as `info.name` unless several
    /// devices share a name (all SlimeVR trackers that come in through
    /// steamvr_lh are "SlimeVR Virtual Tracker"), then the serial is added.
    label: String,
    space: Option<xr::Space>,
    last_valid: Option<Instant>,
}

struct Probe {
    // Field order matters for drop: spaces first, then the list they came from.
    devices: Vec<Device>,
    list: XDevList,
    generation: u64,
    base: xr::Space,
    base_name: &'static str,
    view: xr::Space,
    last_generation_check: Instant,
}

fn main() -> Result<()> {
    let args = Args::parse();
    if !(args.hz.is_finite() && args.hz > 0.0) {
        bail!("--hz must be a positive number, got {}", args.hz);
    }

    // Ctrl-C / SIGTERM / SIGHUP set `quit`; a second one exits immediately.
    let quit = Arc::new(AtomicBool::new(false));
    for sig in [SIGINT, SIGTERM, SIGHUP] {
        signal_hook::flag::register_conditional_shutdown(sig, 1, quit.clone())?;
        signal_hook::flag::register(sig, quit.clone())?;
    }

    // ---- Instance -----------------------------------------------------------
    let entry = xdevviz::loader::entry()?;
    let available = entry
        .enumerate_extensions()
        .context("enumerating OpenXR extensions (is Monado running? is the active runtime set?)")?;

    let has_xdev = available
        .other
        .iter()
        .any(|e| e.as_slice() == xdev::EXTENSION_NAME);
    let mut missing = vec![];
    if !available.mnd_headless {
        missing.push("XR_MND_headless");
    }
    if !available.khr_convert_timespec_time {
        missing.push("XR_KHR_convert_timespec_time");
    }
    if !has_xdev {
        missing.push("XR_MNDX_xdev_space");
    }
    if !missing.is_empty() {
        bail!(
            "runtime is missing required extensions: {}. Is the active OpenXR runtime Monado?",
            missing.join(", ")
        );
    }

    let mut exts = xr::ExtensionSet::default();
    exts.mnd_headless = true;
    exts.khr_convert_timespec_time = true;
    exts.other.push(xdev::EXTENSION_NAME.to_vec());

    let instance = entry
        .create_instance(
            &xr::ApplicationInfo {
                application_name: "xdevviz-probe",
                application_version: 1,
                engine_name: "xdevviz",
                engine_version: 1,
                api_version: xr::Version::new(1, 0, 32),
            },
            &exts,
            &[],
        )
        .context("xrCreateInstance")?;

    let props = instance.properties()?;
    println!("Runtime: {} {}", props.runtime_name, props.runtime_version);

    let system = instance
        .system(xr::FormFactor::HEAD_MOUNTED_DISPLAY)
        .context("no HMD system (is the headset connected and Monado started?)")?;
    let sys_props = instance.system_properties(system)?;
    println!("System:  {}", sys_props.system_name);

    if !xdev::system_supports_xdev_space(&instance, system)? {
        bail!("system reports supportsXDevSpace = false");
    }
    let fns = XDevFns::load(&instance)?;

    // ---- Session ------------------------------------------------------------
    // SAFETY: headless sessions have no graphics handles to get wrong.
    let (session, _frame_waiter, _frame_stream) = unsafe {
        instance.create_session::<xr::Headless>(system, &xr::headless::SessionCreateInfo {})
    }
    .context("xrCreateSession (headless)")?;

    let mut events = xr::EventDataBuffer::new();
    let mut running = false;
    let mut probe: Option<Probe> = None;
    let mut exit_deadline: Option<Instant> = None;
    let tick = Duration::from_secs_f32(1.0 / args.hz.clamp(0.5, 120.0));

    'main: loop {
        // Ctrl-C: ask the runtime to stop the session cleanly (READY -> ... ->
        // STOPPING -> xrEndSession -> IDLE -> EXITING), with a timeout.
        if quit.load(Ordering::SeqCst) && exit_deadline.is_none() {
            exit_deadline = Some(Instant::now() + Duration::from_secs(2));
            if running {
                let _ = session.request_exit();
            } else {
                break;
            }
        }
        if exit_deadline.is_some_and(|d| Instant::now() > d) {
            eprintln!("timed out waiting for the session to stop; exiting anyway");
            break;
        }

        while let Some(event) = instance.poll_event(&mut events)? {
            match event {
                xr::Event::SessionStateChanged(e) => {
                    eprintln!("[session] state -> {:?}", e.state());
                    match e.state() {
                        xr::SessionState::READY => {
                            session.begin(xr::ViewConfigurationType::PRIMARY_STEREO)?;
                            running = true;
                        }
                        xr::SessionState::STOPPING => {
                            session.end()?;
                            running = false;
                        }
                        xr::SessionState::EXITING | xr::SessionState::LOSS_PENDING => break 'main,
                        _ => {}
                    }
                }
                xr::Event::InstanceLossPending(_) => {
                    eprintln!("[instance] loss pending (Monado shutting down)");
                    break 'main;
                }
                _ => {}
            }
        }

        if !running {
            std::thread::sleep(Duration::from_millis(20));
            continue;
        }

        if probe.is_none() {
            let p = Probe::new(&session, fns, args.local)?;
            if !p.print_devices() {
                quit.store(true, Ordering::SeqCst);
            }
            probe = Some(p);
            if args.list_only {
                quit.store(true, Ordering::SeqCst);
                continue;
            }
            println!("\nStarting pose loop in 2 s (Ctrl-C to quit)...");
            std::thread::sleep(Duration::from_secs(2));
        }
        let p = probe.as_mut().unwrap();

        // Once Ctrl-C was pressed we only wait for the session to stop. Don't
        // print any more: with `| tee`, tee got the same SIGINT and is gone.
        if exit_deadline.is_none() {
            p.maybe_reenumerate(&session, fns)?;
            if !p.print_poses(&instance, args.log)? {
                quit.store(true, Ordering::SeqCst);
            }
        }
        std::thread::sleep(tick);
    }

    drop(probe);
    Ok(())
}

impl Probe {
    fn new(session: &xr::Session<xr::Headless>, fns: XDevFns, force_local: bool) -> Result<Self> {
        // Why STAGE: it's the floor-level, room-fixed space defined by your
        // Lighthouse/room setup, the same frame SteamVR draws devices in, and
        // stable across recenters. LOCAL is the fallback: always present, but
        // its origin is wherever the HMD was at session start / last recenter.
        let available = session.enumerate_reference_spaces()?;
        let (ty, base_name) = if !force_local && available.contains(&xr::ReferenceSpaceType::STAGE)
        {
            (xr::ReferenceSpaceType::STAGE, "STAGE")
        } else {
            (xr::ReferenceSpaceType::LOCAL, "LOCAL")
        };
        let base = session.create_reference_space(ty, xr::Posef::IDENTITY)?;
        // VIEW is only used to flag which xdev is (probably) the HMD.
        let view =
            session.create_reference_space(xr::ReferenceSpaceType::VIEW, xr::Posef::IDENTITY)?;

        let list = XDevList::new(fns, session.as_raw())?;
        let generation = list.generation()?;
        let devices = enumerate(&list, session)?;
        Ok(Self {
            devices,
            list,
            generation,
            base,
            base_name,
            view,
            last_generation_check: Instant::now(),
        })
    }

    /// Re-create the list if the runtime says the device set changed. On
    /// current Monado this never fires (generation is hardcoded to 1), but it
    /// costs nothing and will start working if Monado gains hotplug.
    fn maybe_reenumerate(
        &mut self,
        session: &xr::Session<xr::Headless>,
        fns: XDevFns,
    ) -> Result<()> {
        if self.last_generation_check.elapsed() < Duration::from_secs(2) {
            return Ok(());
        }
        self.last_generation_check = Instant::now();
        let g = self.list.generation()?;
        if g != self.generation {
            eprintln!(
                "[xdev] generation {} -> {g}, re-enumerating",
                self.generation
            );
            self.devices.clear();
            self.list = XDevList::new(fns, session.as_raw())?;
            self.generation = self.list.generation()?;
            self.devices = enumerate(&self.list, session)?;
            self.print_devices();
        }
        Ok(())
    }

    /// Returns false if stdout is gone (see [`emit`]).
    fn print_devices(&self) -> bool {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "\nBase space: {}   xdev list generation: {}   devices: {}",
            self.base_name,
            self.generation,
            self.devices.len()
        );
        let _ = writeln!(
            out,
            "{:>3}  {:>5}  {:<5}  {:<40}  serial",
            "#", "id", "space", "name"
        );
        for (i, d) in self.devices.iter().enumerate() {
            let space = match (&d.space, d.info.can_create_space) {
                (Some(_), _) => "yes",
                (None, true) => "FAIL",
                (None, false) => "no",
            };
            let _ = writeln!(
                out,
                "{:>3}  {:>5}  {:<5}  {:<40}  {}",
                i, d.info.id, space, d.info.name, d.info.serial
            );
        }
        out.push_str("  space=no   -> Monado found no pose input it knows for this device (canCreateSpace=false)\n");
        out.push_str("  space=FAIL -> canCreateSpace=true but xrCreateXDevSpaceMNDX failed (see warning above)\n");
        emit(&out)
    }

    /// Returns Ok(false) if stdout is gone (see [`emit`]).
    fn print_poses(&mut self, instance: &xr::Instance, log: bool) -> Result<bool> {
        let t = xdevviz::time::now(instance)?;
        let view = self.view.locate(&self.base, t)?;
        let now = Instant::now();

        let mut out = String::new();
        if !log {
            // Cursor home, then overwrite in place (see the end of this
            // function). Clearing the whole screen first makes it flicker.
            out.push_str("\x1b[H");
            let _ = writeln!(
                out,
                "xdevviz-probe  base={}  t={} ns   flags: O=orientation P=position, v=valid t=tracked",
                self.base_name,
                t.as_nanos()
            );
            let _ = writeln!(
                out,
                "{:<LABEL_W$} {:<9} {:>24}   {:>22}   note",
                "device", "flags", "position x,y,z (m)", "yaw,pitch,roll (deg)"
            );
        }

        for d in &mut self.devices {
            let label: String = d.label.chars().take(LABEL_W).collect();
            let Some(space) = &d.space else {
                let _ = writeln!(out, "{label:<LABEL_W$} (no space: canCreateSpace=false)");
                continue;
            };
            let loc = space.locate(&self.base, t)?;
            let f = loc.location_flags;
            let pos_ok = f.contains(xr::SpaceLocationFlags::POSITION_VALID);
            let rot_ok = f.contains(xr::SpaceLocationFlags::ORIENTATION_VALID);
            if pos_ok || rot_ok {
                d.last_valid = Some(now);
            }

            let p = loc.pose.position;
            let (yaw, pitch, roll) = ypr_deg(loc.pose.orientation);
            let mut note = String::new();
            if !pos_ok && !rot_ok {
                match d.last_valid {
                    Some(lv) => {
                        let _ = write!(
                            note,
                            "invalid for {:.1}s",
                            now.duration_since(lv).as_secs_f32()
                        );
                    }
                    None => note.push_str("never valid"),
                }
            } else if looks_like_hmd(&loc, &view) {
                note.push_str("<- HMD? (matches VIEW)");
            }

            let _ = writeln!(
                out,
                "{label:<LABEL_W$} {:<9} {:>7.3},{:>7.3},{:>7.3}     {:>6.1},{:>6.1},{:>6.1}   {}",
                flags_str(f),
                p.x,
                p.y,
                p.z,
                yaw,
                pitch,
                roll,
                note
            );
        }
        if log {
            out.push('\n');
        } else {
            // Erase leftovers at the end of each line and below the table.
            out = out.replace('\n', "\x1b[K\n");
            out.push_str("\x1b[J");
        }
        Ok(emit(&out))
    }
}

/// Width of the device column in the pose table. Fits
/// "SlimeVR Virtual Tracker human://LEFT_FOOT".
const LABEL_W: usize = 42;

/// Writes to stdout. Returns false if stdout is closed (e.g. `| tee` was
/// killed by the same Ctrl-C), so the caller can shut down cleanly instead of
/// panicking the way `print!` does on a broken pipe.
fn emit(s: &str) -> bool {
    let mut out = std::io::stdout().lock();
    out.write_all(s.as_bytes())
        .and_then(|_| out.flush())
        .is_ok()
}

fn enumerate(list: &XDevList, session: &xr::Session<xr::Headless>) -> Result<Vec<Device>> {
    let infos = list
        .ids()?
        .into_iter()
        .map(|id| list.info(id))
        .collect::<Result<Vec<_>>>()?;
    let mut devices = vec![];
    for info in &infos {
        let info = info.clone();
        let id = info.id;
        let shared_name = infos.iter().filter(|o| o.name == info.name).count() > 1;
        let label = if shared_name && !info.serial.is_empty() {
            format!("{} {}", info.name, info.serial)
        } else {
            info.name.clone()
        };
        let space = if info.can_create_space {
            match list.create_space(session.as_raw(), id) {
                // SAFETY: freshly created space handle belonging to `session`.
                Ok(raw) => Some(unsafe { xr::Space::reference_from_raw(session.clone(), raw) }),
                Err(e) => {
                    eprintln!("warning: '{}': {e:#}", info.name);
                    None
                }
            }
        } else {
            None
        };
        devices.push(Device {
            info,
            label,
            space,
            last_valid: None,
        });
    }
    Ok(devices)
}

/// "OvOt PvPt" style, with '-' for missing bits. Valid = the runtime has a
/// usable value (may be inferred/predicted); tracked = actively measured now.
fn flags_str(f: xr::SpaceLocationFlags) -> String {
    let b = |flag, s: &'static str| if f.contains(flag) { s } else { "--" };
    format!(
        "{}{}{}{}",
        b(xr::SpaceLocationFlags::ORIENTATION_VALID, "Ov"),
        b(xr::SpaceLocationFlags::ORIENTATION_TRACKED, "Ot"),
        b(xr::SpaceLocationFlags::POSITION_VALID, "Pv"),
        b(xr::SpaceLocationFlags::POSITION_TRACKED, "Pt"),
    )
}

/// Monado's VIEW space is the HMD's head pose, so the xdev whose pose matches
/// it (within a few cm) is almost certainly the headset. The extension doesn't
/// tell us device roles, so this heuristic is how we'll skip the HMD later.
fn looks_like_hmd(dev: &xr::SpaceLocation, view: &xr::SpaceLocation) -> bool {
    let need = xr::SpaceLocationFlags::POSITION_VALID;
    if !dev.location_flags.contains(need) || !view.location_flags.contains(need) {
        return false;
    }
    let (a, b) = (dev.pose.position, view.pose.position);
    let d2 = (a.x - b.x).powi(2) + (a.y - b.y).powi(2) + (a.z - b.z).powi(2);
    d2 < 0.05 * 0.05
}

/// Quaternion -> yaw (about +Y), pitch (about +X), roll (about +Z), degrees.
/// OpenXR is Y-up, -Z forward. Display only.
fn ypr_deg(q: xr::Quaternionf) -> (f32, f32, f32) {
    let (x, y, z, w) = (q.x, q.y, q.z, q.w);
    let yaw = (2.0 * (w * y + x * z)).atan2(1.0 - 2.0 * (x * x + y * y));
    let pitch = (2.0 * (w * x - y * z)).clamp(-1.0, 1.0).asin();
    let roll = (2.0 * (w * z + x * y)).atan2(1.0 - 2.0 * (x * x + z * z));
    (yaw.to_degrees(), pitch.to_degrees(), roll.to_degrees())
}
