//! xdevviz: draws Monado's tracked devices (controllers, SlimeVR trackers)
//! as an OpenXR overlay, on top of the running game.
//!
//! One box per device (elongated for controllers, a flat puck for trackers)
//! with an X/Y/Z axis gizmo while tracked, greyed out while not tracked,
//! hidden when lost. With `--models`, Knuckles and Vive/Tundra trackers use
//! 3D models from the user's own SteamVR install (see `models.rs`). The
//! device list comes from XR_MNDX_xdev_space, the same as `xdevviz-probe`.

use std::sync::atomic::{AtomicBool, Ordering};

use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM, SIGUSR1};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use clap::Parser;
use glam::Mat4;
use openxr as xr;
use std::collections::HashMap;
use std::path::PathBuf;
use xdevviz::devices::{self, Hidden, Kind, Look, TrackState};

use xdevviz::gfx::{self, BoxInstance, Gpu, MeshDraw, MeshId, Renderer, Target};
use xdevviz::models;
use xdevviz::wayvr::{WayVrState, WayVrWatcher};
use xdevviz::xdev::{self, XDevFns, XDevList};
use xdevviz::{math, overlay};

const VIEW_TYPE: xr::ViewConfigurationType = xr::ViewConfigurationType::PRIMARY_STEREO;

#[derive(Parser)]
#[command(version, about = "Draw Monado tracked devices as an OpenXR overlay")]
struct Args {
    /// Overlay placement (z-order among overlay apps). WayVR uses 5: the
    /// default draws above it, so devices are always visible (also over
    /// WayVR's panels). 4 or lower draws below WayVR, but then WayVR's skybox
    /// (when no game is running) covers the devices.
    #[arg(long, default_value_t = overlay::DEFAULT_PLACEMENT)]
    placement: u32,
    /// Use the LOCAL reference space even if STAGE exists.
    #[arg(long)]
    local: bool,
    /// Debug: fill the whole layer with a faint magenta haze. If you see the
    /// haze, Monado is compositing this overlay.
    #[arg(long)]
    tint: bool,
    /// Debug: once devices are in view, copy one frame back from the GPU,
    /// report how many pixels are drawn in each eye, and quit.
    #[arg(long)]
    self_test: bool,
    /// Show devices all the time, not only while WayVR's overlay is open.
    #[arg(long)]
    always: bool,
    /// Don't draw controllers.
    #[arg(long)]
    no_controllers: bool,
    /// Don't draw trackers.
    #[arg(long)]
    no_trackers: bool,
    /// Only draw devices whose name or serial contains this text (case
    /// insensitive). Repeat to allow several, e.g. --only Knuckles --only CHEST.
    #[arg(long, value_name = "TEXT")]
    only: Vec<String>,
    /// Don't draw devices whose name or serial contains this text (case
    /// insensitive). Repeatable, e.g. --exclude FOOT.
    #[arg(long, value_name = "TEXT")]
    exclude: Vec<String>,
    /// Size multiplier for device shapes and gizmos.
    #[arg(long, default_value_t = 1.0, value_name = "FACTOR")]
    scale: f32,
    /// Don't draw the X/Y/Z axis gizmos.
    #[arg(long)]
    no_gizmo: bool,
    /// Draw Knuckles and Vive/Tundra trackers with 3D models instead of
    /// boxes. Models are not part of xdevviz: they're read from your own
    /// SteamVR install, or from your own folder (see --model-dir). Devices
    /// without a model keep their box.
    #[arg(long)]
    models: bool,
    /// Folder searched first for models, laid out like SteamVR's
    /// (<DIR>/<name>/<name>.obj). Repeatable. Implies --models.
    #[arg(long, value_name = "DIR")]
    model_dir: Vec<PathBuf>,
    /// The `wayvrctl` used to ask whether WayVR is open. By default xdevviz
    /// tries `wayvrctl` on PATH, then ~/.cargo/bin and ~/.local/bin, since
    /// launchers such as Envision may not have those on PATH.
    #[arg(long, value_name = "PATH")]
    wayvrctl: Option<PathBuf>,
}

impl Args {
    /// Which devices to draw, from --no-controllers/--no-trackers/--only/--exclude.
    fn wants(&self, kind: Kind, name: &str, serial: &str) -> bool {
        let text = format!("{name} {serial}").to_lowercase();
        let has = |needle: &String| text.contains(&needle.to_lowercase());
        !(self.no_controllers && kind == Kind::Controller)
            && !(self.no_trackers && kind == Kind::Tracker)
            && (self.only.is_empty() || self.only.iter().any(has))
            && !self.exclude.iter().any(has)
    }
}

/// How long devices take to fade in or out when WayVR is shown or hidden.
const FADE_TIME: f32 = 0.15;

/// Is the point inside this eye's view frustum?
fn in_view(view_proj: Mat4, p: glam::Vec3) -> bool {
    let c = view_proj * p.extend(1.0);
    c.w > 0.0 && c.x.abs() <= c.w && c.y.abs() <= c.w
}

/// One drawable device: its display label, space, kind and tracking memory.
struct Device {
    label: String,
    kind: Kind,
    /// Which model this device would use with `--models`, if any.
    model_name: Option<&'static str>,
    /// The uploaded model and its model -> grip transform, once loaded.
    model: Option<(MeshId, Mat4)>,
    space: xr::Space,
    state: TrackState,
    look: Option<Look>,
    /// Locating this device failed last frame (warned about once per streak).
    locate_failed: bool,
}

fn main() -> Result<()> {
    let args = Args::parse();

    if !(args.scale > 0.0 && args.scale.is_finite()) {
        bail!("--scale must be a positive number");
    }

    // Signals only set atomic flags (the signal-safe way); the frame loop
    // acts on them. Ctrl-C (SIGINT), SIGTERM (what launchers such as an
    // Envision plugin send) and SIGHUP request a clean exit; a second one
    // while the first is pending exits immediately. SIGUSR1 toggles drawing:
    // `pkill -USR1 xdevviz`.
    let quit = Arc::new(AtomicBool::new(false));
    for sig in [SIGINT, SIGTERM, SIGHUP] {
        signal_hook::flag::register_conditional_shutdown(sig, 1, quit.clone())?;
        signal_hook::flag::register(sig, quit.clone())?;
    }
    let toggle = Arc::new(AtomicBool::new(false));
    signal_hook::flag::register(SIGUSR1, toggle.clone())?;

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
    if !available.khr_vulkan_enable2 {
        missing.push("XR_KHR_vulkan_enable2");
    }
    if !available.extx_overlay {
        missing.push("XR_EXTX_overlay");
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
    exts.khr_vulkan_enable2 = true;
    exts.extx_overlay = true;
    exts.other.push(xdev::EXTENSION_NAME.to_vec());

    let instance = entry
        .create_instance(
            &xr::ApplicationInfo {
                application_name: "xdevviz",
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
    if !xdev::system_supports_xdev_space(&instance, system)? {
        bail!("system reports supportsXDevSpace = false");
    }
    let fns = XDevFns::load(&instance)?;

    let blend_mode = instance.enumerate_environment_blend_modes(system, VIEW_TYPE)?[0];
    let views = instance.enumerate_view_configuration_views(system, VIEW_TYPE)?;
    if views.len() != gfx::VIEW_COUNT as usize {
        bail!("expected 2 views, runtime has {}", views.len());
    }
    // Multiview renders both eyes into one image array, so both eyes get the
    // larger of the two recommended sizes.
    let width = views[0]
        .recommended_image_rect_width
        .max(views[1].recommended_image_rect_width);
    let height = views[0]
        .recommended_image_rect_height
        .max(views[1].recommended_image_rect_height);

    // ---- Vulkan + session -----------------------------------------------------
    // Drop order matters: everything Vulkan-backed that the session or
    // swapchain touches must go before `gpu`. See the explicit drops at the end.
    let gpu = Gpu::new(&instance, system)?;
    // SAFETY: `gpu` was created through this instance and outlives the session.
    let (session, mut frame_waiter, mut frame_stream) = unsafe {
        overlay::create_session(
            &instance,
            system,
            &gpu.session_create_info(),
            args.placement,
        )?
    };
    println!(
        "Overlay session created (placement {}, WayVR uses 5)",
        args.placement
    );

    let format = gfx::pick_swapchain_format(&session)?;
    let mut renderer = Renderer::new(&gpu, format)?;
    if args.tint {
        // Magenta at 12% opacity, premultiplied.
        renderer.clear_color = [0.12, 0.0, 0.12, 0.12];
        println!("--tint: the whole view should have a faint magenta haze");
    }
    let mut target = Target::new(&session, &renderer, width, height, args.self_test)?;
    println!("Swapchain: {width}x{height} per eye, {format:?}");

    let spaces = session.enumerate_reference_spaces()?;
    let (base_type, base_name) = if !args.local && spaces.contains(&xr::ReferenceSpaceType::STAGE) {
        (xr::ReferenceSpaceType::STAGE, "STAGE")
    } else {
        (xr::ReferenceSpaceType::LOCAL, "LOCAL")
    };
    let base = session.create_reference_space(base_type, xr::Posef::IDENTITY)?;
    println!("Base space: {base_name}");

    // ---- Devices --------------------------------------------------------------
    // The list is a startup snapshot: Monado has no device hotplug
    // (generation number is always 1), so enumerating once is enough.
    let xdev_list = XDevList::new(fns, session.as_raw())?;
    let mut devices = enumerate_devices(&xdev_list, &session, &args)?;
    println!("Devices with a pose: {}", devices.len());
    for d in &devices {
        println!("  {:<44} {:?}", d.label, d.kind);
    }
    if args.models || !args.model_dir.is_empty() {
        load_models(&mut devices, &mut renderer, &args.model_dir);
    }

    // ---- Frame loop -----------------------------------------------------------
    let mut events = xr::EventDataBuffer::new();
    let mut running = false;
    let mut exit_deadline: Option<Instant> = None;
    let mut frames_drawn = 0u32;
    let mut last_summary = String::new();
    let mut last_summary_at = Instant::now();
    // Devices are drawn while WayVR's overlay is open (unless --always).
    // `fade` eases between 0 (hidden) and 1 (shown).
    let wayvr =
        (!args.always && !args.self_test).then(|| WayVrWatcher::spawn(args.wayvrctl.clone()));
    let mut last_wayvr_state: Option<WayVrState> = None;
    let mut fade = if wayvr.is_some() { 0.0f32 } else { 1.0 };
    let mut last_frame = Instant::now();
    let style = devices::Style {
        scale: args.scale,
        gizmo: !args.no_gizmo,
    };
    let mut toggled_off = false;

    // The frame loop runs in a closure so that any error, including Monado
    // going away mid-frame, still reaches the ordered teardown below.
    let loop_result = (|| -> Result<()> {
        'main: loop {
            if quit.load(Ordering::SeqCst) && exit_deadline.is_none() {
                exit_deadline = Some(Instant::now() + Duration::from_secs(3));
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
                                session.begin(VIEW_TYPE)?;
                                running = true;
                            }
                            xr::SessionState::STOPPING => {
                                session.end()?;
                                running = false;
                            }
                            xr::SessionState::EXITING | xr::SessionState::LOSS_PENDING => {
                                break 'main
                            }
                            _ => {}
                        }
                    }
                    xr::Event::MainSessionVisibilityChangedEXTX(e) => {
                        eprintln!("[overlay] main app visible: {}", e.visible());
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

            // Blocks until Monado wants the next frame, and tells us when it will
            // be shown. Everything is located at that predicted time, so devices
            // don't lag behind your hands.
            let state = frame_waiter.wait()?;
            frame_stream.begin()?;
            let t = state.predicted_display_time;
            if !state.should_render {
                frame_stream.end(t, blend_mode, &[])?;
                continue;
            }

            let (view_flags, views) = session.locate_views(VIEW_TYPE, t, &base)?;
            let views_ok = view_flags.contains(
                xr::ViewStateFlags::POSITION_VALID | xr::ViewStateFlags::ORIENTATION_VALID,
            );
            let head = views_ok.then(|| {
                (math::vec3(views[0].pose.position) + math::vec3(views[1].pose.position)) * 0.5
            });

            // Locate every device, decide how it looks, and collect its boxes
            // with its distance from the head for sorting.
            let now = Instant::now();
            let mut drawn: Vec<(f32, Option<MeshDraw>, Vec<BoxInstance>)> = vec![];
            for d in &mut devices {
                let loc = match d.space.locate(&base, t) {
                    Ok(loc) => {
                        d.locate_failed = false;
                        loc
                    }
                    // Monado is gone: end the loop and tear down as usual.
                    Err(e) if is_runtime_gone(e) => return Err(e.into()),
                    // Anything else only hides this device for this frame,
                    // instead of quitting and hiding every device.
                    Err(e) => {
                        if !d.locate_failed {
                            eprintln!("warning: locating '{}' failed ({e:?}); hiding it", d.label);
                            d.locate_failed = true;
                        }
                        d.look = Some(Look::Hidden(Hidden::Invalid));
                        continue;
                    }
                };
                let pos = math::vec3(loc.pose.position);
                let dist = head.map(|h| h.distance(pos));
                let pos_valid = loc
                    .location_flags
                    .contains(xr::SpaceLocationFlags::POSITION_VALID);
                if d.state.observe_hmd(if pos_valid { dist } else { None }) {
                    d.look = None; // the headset itself: never drawn
                    continue;
                }
                let look = d.state.update(loc.location_flags, dist, now);
                d.look = Some(look);
                let dist = dist.unwrap_or(0.0);
                match (d.model, devices::model_tint(look)) {
                    (Some((mesh, grip_from_model)), Some((tint, grey))) => {
                        let mesh = MeshDraw {
                            mesh,
                            model: devices::device_frame(loc.pose, &style) * grip_from_model,
                            tint,
                            grey,
                        };
                        let gizmo = devices::gizmo_boxes(loc.pose, look, &style);
                        drawn.push((dist, Some(mesh), gizmo));
                    }
                    (Some(_), None) => {} // hidden
                    (None, _) => {
                        let boxes = devices::boxes(d.kind, loc.pose, look, &style);
                        if !boxes.is_empty() {
                            drawn.push((dist, None, boxes));
                        }
                    }
                }
            }
            // Painter's algorithm: farthest device first, so nearer translucent
            // devices blend over farther ones.
            drawn.sort_by(|a, b| b.0.total_cmp(&a.0));
            let mut meshes: Vec<MeshDraw> = drawn.iter().filter_map(|(_, m, _)| *m).collect();
            let mut boxes: Vec<BoxInstance> = drawn.into_iter().flat_map(|(_, _, b)| b).collect();

            // Show only while WayVR is open. If WayVR's state is unknown (not
            // running, no wayvrctl), show devices rather than nothing.
            let show = match wayvr.as_ref().map(WayVrWatcher::state) {
                None => true,
                Some(state) => {
                    if last_wayvr_state != Some(state) {
                        println!(
                            "[wayvr] {}",
                            match state {
                                WayVrState::Open => "open: showing devices",
                                WayVrState::Closed => "hidden: hiding devices",
                                WayVrState::Unknown =>
                                    "state unknown (not running? no wayvrctl?): showing devices",
                            }
                        );
                        last_wayvr_state = Some(state);
                    }
                    state != WayVrState::Closed
                }
            };
            if toggle.swap(false, Ordering::SeqCst) {
                toggled_off = !toggled_off;
                println!(
                    "[toggle] SIGUSR1: devices {}",
                    if toggled_off {
                        "off"
                    } else if wayvr.is_some() {
                        "on (shown while WayVR is open)"
                    } else {
                        "on"
                    }
                );
            }
            let show = show && !toggled_off;
            let dt = last_frame.elapsed().as_secs_f32();
            last_frame = Instant::now();
            let step = dt / FADE_TIME;
            fade = if show {
                (fade + step).min(1.0)
            } else {
                (fade - step).max(0.0)
            };
            if fade <= 0.0 {
                boxes.clear();
                meshes.clear();
            } else if fade < 1.0 {
                for b in &mut boxes {
                    b.color[3] *= fade;
                }
                for m in &mut meshes {
                    m.tint[3] *= fade;
                }
            }

            let view_proj = if views_ok {
                [
                    math::view_projection(&views[0]),
                    math::view_projection(&views[1]),
                ]
            } else {
                [Mat4::IDENTITY; 2]
            };
            let boxes: &[BoxInstance] = if views_ok { &boxes } else { &[] };
            let meshes: &[MeshDraw] = if views_ok { &meshes } else { &[] };

            let image = target.swapchain.acquire_image()?;
            target.swapchain.wait_image(xr::Duration::INFINITE)?;
            renderer.render(&target, image, view_proj, meshes, boxes)?;
            if args.self_test && exit_deadline.is_none() {
                // Count frames where some box's center is inside an eye's view.
                let centers = boxes
                    .iter()
                    .map(|b| glam::Vec3::new(b.model[12], b.model[13], b.model[14]))
                    .chain(meshes.iter().map(|m| m.model.w_axis.truncate()));
                let any_in_view = centers
                    .into_iter()
                    .any(|c| view_proj.iter().any(|vp| in_view(*vp, c)));
                frames_drawn = if any_in_view { frames_drawn + 1 } else { 0 };
                // Wait a few frames so the runtime has settled, then check one.
                if frames_drawn == 30 {
                    println!("[self-test] {}", summarize(&devices));
                    let pixels = renderer.read_back(&target, image)?;
                    report_coverage(&pixels, target.extent.width, target.extent.height);
                    quit.store(true, Ordering::SeqCst);
                }
            }
            target.swapchain.release_image()?;

            // Always submit the layer, even when it's fully transparent: WayVR's
            // source notes that Monado misbehaves when an overlay submits none.
            // Before tracking is valid the runtime may hand back a zeroed
            // orientation, which xrEndFrame rejects, so use identity then.
            let rect = target.rect();
            let layer_pose = |v: &xr::View| {
                if views_ok {
                    v.pose
                } else {
                    xr::Posef::IDENTITY
                }
            };
            let proj_views = [0u32, 1].map(|i| {
                xr::CompositionLayerProjectionView::new()
                    .pose(layer_pose(&views[i as usize]))
                    .fov(views[i as usize].fov)
                    .sub_image(
                        xr::SwapchainSubImage::new()
                            .swapchain(&target.swapchain)
                            .image_array_index(i)
                            .image_rect(rect),
                    )
            });
            frame_stream.end(
                t,
                blend_mode,
                &[&xr::CompositionLayerProjection::new()
                    // Use our alpha channel, so everything we don't draw is see-through.
                    .layer_flags(xr::CompositionLayerFlags::BLEND_TEXTURE_SOURCE_ALPHA)
                    .space(&base)
                    .views(&proj_views)],
            )?;

            // A one-line summary whenever something changes (at most once a second).
            if last_summary_at.elapsed() >= Duration::from_secs(1) {
                let summary = summarize(&devices);
                if summary != last_summary {
                    println!("[devices] {summary}");
                    last_summary = summary;
                }
                last_summary_at = Instant::now();
            }
        }
        Ok(())
    })();

    // Monado stopping is a normal way for us to end, not a failure.
    let loop_result = match loop_result {
        Err(e) if runtime_gone(&e) => {
            println!("Monado went away ({e:#}); shutting down");
            Ok(())
        }
        other => other,
    };

    // OpenXR objects first (they reference Vulkan images), then Vulkan.
    drop(devices);
    drop(xdev_list);
    drop(base);
    drop(target);
    drop((session, frame_waiter, frame_stream));
    drop(renderer);
    drop(gpu);
    loop_result?;
    println!("exited cleanly");
    Ok(())
}

/// Errors that mean the runtime (Monado) is gone or going: the service
/// stopped or crashed, so the session or instance can't be used anymore.
fn runtime_gone(e: &anyhow::Error) -> bool {
    e.chain().any(|cause| {
        cause
            .downcast_ref::<xr::sys::Result>()
            .is_some_and(|&r| is_runtime_gone(r))
    })
}

/// The OpenXR results behind [`runtime_gone`].
fn is_runtime_gone(r: xr::sys::Result) -> bool {
    matches!(
        r,
        xr::sys::Result::ERROR_INSTANCE_LOST
            | xr::sys::Result::ERROR_SESSION_LOST
            | xr::sys::Result::ERROR_RUNTIME_FAILURE
            | xr::sys::Result::ERROR_RUNTIME_UNAVAILABLE
    )
}

/// `--models`: loads and uploads a model for every device that has one
/// (each file once, shared by devices that use it). Any problem only costs
/// that device its model: it keeps its box, with a message saying why.
fn load_models(devices: &mut [Device], renderer: &mut Renderer, extra_dirs: &[PathBuf]) {
    let roots = models::search_roots(extra_dirs);
    let mut loaded: HashMap<&'static str, Option<(MeshId, Mat4)>> = HashMap::new();
    for d in devices.iter_mut() {
        let Some(name) = d.model_name else { continue };
        d.model = *loaded.entry(name).or_insert_with(|| {
            let Some(path) = models::find(&roots, name) else {
                println!("[models] {name}: not found, keeping boxes. Searched:");
                for r in &roots {
                    println!("           {}", r.display());
                }
                return None;
            };
            let result = models::load(&path).and_then(|data| {
                let mesh = renderer.upload_model(&data)?;
                Ok((mesh, data.grip_from_model, data.indices.len() / 3))
            });
            match result {
                Ok((mesh, grip_from_model, triangles)) => {
                    println!(
                        "[models] {name}: {} ({triangles} triangles)",
                        path.display()
                    );
                    Some((mesh, grip_from_model))
                }
                Err(e) => {
                    println!("[models] {name}: {e:#}; keeping boxes");
                    None
                }
            }
        });
    }
}

/// Every xdev Monado can give a space for. Names that repeat (all SlimeVR
/// trackers are "SlimeVR Virtual Tracker") get their serial appended.
fn enumerate_devices(
    list: &XDevList,
    session: &xr::Session<xr::Vulkan>,
    args: &Args,
) -> Result<Vec<Device>> {
    let infos = list
        .ids()?
        .into_iter()
        .map(|id| list.info(id))
        .collect::<Result<Vec<_>>>()?;
    let mut devices = vec![];
    for info in &infos {
        if !info.can_create_space {
            continue; // e.g. "Pimax 5K Super": no pose input
        }
        let kind = devices::classify(&info.name);
        if !args.wants(kind, &info.name, &info.serial) {
            println!("  (filtered out: {} {})", info.name, info.serial);
            continue;
        }
        let raw = match list.create_space(session.as_raw(), info.id) {
            Ok(raw) => raw,
            Err(e) => {
                eprintln!("warning: '{}': {e:#}", info.name);
                continue;
            }
        };
        // SAFETY: freshly created space handle belonging to `session`.
        let space = unsafe { xr::Space::reference_from_raw(session.clone(), raw) };
        let shared_name = infos.iter().filter(|o| o.name == info.name).count() > 1;
        let label = if shared_name && !info.serial.is_empty() {
            format!("{} {}", info.name, info.serial)
        } else {
            info.name.clone()
        };
        devices.push(Device {
            kind,
            model_name: models::model_name_for(&info.name),
            model: None,
            label,
            space,
            state: TrackState::default(),
            look: None,
            locate_failed: false,
        });
    }
    Ok(devices)
}

/// e.g. "8 shown (2 controllers, 6 trackers); untracked: Valve Knuckles Left; hidden (too far): ...; HMD: Pimax REF-HMD"
fn summarize(devices: &[Device]) -> String {
    let (mut controllers, mut trackers, mut other) = (0, 0, 0);
    let mut untracked = vec![];
    let mut hidden = vec![];
    let mut hmd = vec![];
    for d in devices {
        match d.look {
            None => hmd.push(d.label.as_str()),
            Some(Look::Tracked) => match d.kind {
                Kind::Controller => controllers += 1,
                Kind::Tracker => trackers += 1,
                Kind::Other => other += 1,
            },
            Some(Look::Untracked(_)) => untracked.push(d.label.as_str()),
            Some(Look::Hidden(why)) => {
                let why = match why {
                    Hidden::NeverValid => "never valid",
                    Hidden::Invalid => "invalid",
                    Hidden::TooFar => "too far",
                    Hidden::UntrackedTooLong => "untracked >10 s",
                };
                hidden.push(format!("{} ({why})", d.label));
            }
        }
    }
    let mut s = format!("tracked: {controllers} controllers, {trackers} trackers, {other} other");
    if !untracked.is_empty() {
        s += &format!("; untracked: {}", untracked.join(", "));
    }
    if !hidden.is_empty() {
        s += &format!("; hidden: {}", hidden.join(", "));
    }
    if !hmd.is_empty() {
        s += &format!("; skipped as HMD: {}", hmd.join(", "));
    }
    s
}

/// `--self-test` output: per eye, how many pixels have any alpha, where they
/// are, and the most opaque pixel's color.
fn report_coverage(pixels: &[u8], width: u32, height: u32) {
    let (w, h) = (width as usize, height as usize);
    for eye in 0..2 {
        let layer = &pixels[eye * w * h * 4..(eye + 1) * w * h * 4];
        let mut count = 0usize;
        let (mut x0, mut y0, mut x1, mut y1) = (w, h, 0, 0);
        let mut brightest = [0u8; 4];
        for (i, px) in layer.chunks_exact(4).enumerate() {
            if px[3] > 0 {
                count += 1;
                let (x, y) = (i % w, i / w);
                x0 = x0.min(x);
                y0 = y0.min(y);
                x1 = x1.max(x);
                y1 = y1.max(y);
                if px[3] > brightest[3] {
                    brightest.copy_from_slice(px);
                }
            }
        }
        let pct = 100.0 * count as f64 / (w * h) as f64;
        if count == 0 {
            println!("[self-test] eye {eye}: NO pixels drawn (image is fully transparent)");
        } else {
            println!(
                "[self-test] eye {eye}: {count} pixels drawn ({pct:.2}% of the image), \
                 box x {x0}..{x1} y {y0}..{y1}, most opaque RGBA {brightest:?}"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(cli: &[&str]) -> Args {
        Args::parse_from(std::iter::once("xdevviz").chain(cli.iter().copied()))
    }

    const KNUCKLE: (Kind, &str, &str) = (Kind::Controller, "Valve Knuckles Left", "LHR-C44404A4");
    const FOOT: (Kind, &str, &str) = (
        Kind::Tracker,
        "SlimeVR Virtual Tracker",
        "human://LEFT_FOOT",
    );

    fn wants(a: &Args, d: (Kind, &str, &str)) -> bool {
        a.wants(d.0, d.1, d.2)
    }

    #[test]
    fn filters_match_kind_name_and_serial() {
        let all = args(&[]);
        assert!(wants(&all, KNUCKLE) && wants(&all, FOOT));

        let no_trackers = args(&["--no-trackers"]);
        assert!(wants(&no_trackers, KNUCKLE) && !wants(&no_trackers, FOOT));

        // --exclude matches the serial, case insensitive.
        let no_feet = args(&["--exclude", "foot"]);
        assert!(wants(&no_feet, KNUCKLE) && !wants(&no_feet, FOOT));

        // --only is an allow-list; several are OR-ed.
        let only = args(&["--only", "knuckles", "--only", "CHEST"]);
        assert!(wants(&only, KNUCKLE) && !wants(&only, FOOT));
    }
}
