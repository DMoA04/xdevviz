//! Optional 3D device models (`--models`): bring your own.
//!
//! No model files ship with xdevviz. SteamVR's render models are Valve's
//! assets, so they can't go into this MIT/Apache repo; instead they are read
//! at runtime from the user's own SteamVR install. A folder of your own
//! models can also be put first in the search order (`--model-dir`, or
//! `~/.local/share/xdevviz/models`).
//!
//! Layout is SteamVR's: `<root>/<name>/<name>.obj` (+ its `.mtl` and
//! diffuse texture), and optionally `<root>/<name>/<name>.json`.
//!
//! **Alignment.** SteamVR render models are drawn in the device's raw
//! tracking frame. Monado's xdev space for a Knuckles controller is its
//! *grip* pose, which `steamvr_lh` computes as `raw * offset`, the offset
//! coming from `vive_poses.c` (position `0, -0.015, 0.13`, rotation
//! `15.392, -2.071, 0.303` degrees, mirrored for the right hand). That is
//! exactly the `grip` component of Valve's model JSON. So a model is placed
//! at `grip * offset^-1`, with the offset read from the model's own JSON
//! (interpreted like Monado: Z * Y * X Euler angles), or identity when the
//! model has no JSON or no `grip` component.
//!
//! **Trackers** (HTC Vive Tracker 1.0/2.0/3.0, Tundra Tracker) use
//! `XRT_INPUT_GENERIC_TRACKER_POSE`, which `vive_poses.c` gives a zero
//! offset, so their xdev space *is* the raw driver frame and their models
//! (which have no `grip` component) are placed at identity. The names below
//! follow Monado's drivers: `steamvr_lh` names a device
//! `"<manufacturer> <model number>"` (e.g. `HTC VIVE Tracker 3.0 MV`), the
//! `vive` and `survive` drivers use e.g. `Vive Tracker Gen3 (libsurvive)` /
//! `Tundra Tracker Gen3 (vive)`. Not yet verified on tracker hardware.

use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use glam::{Mat4, Quat, Vec3};

/// One vertex as the mesh pipeline reads it (32 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Vertex {
    pub pos: [f32; 3],
    pub normal: [f32; 3],
    pub uv: [f32; 2],
}

/// Tightly packed RGBA8 pixels, sRGB, top row first.
pub struct Texture {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// A loaded model, ready for upload.
pub struct ModelData {
    pub vertices: Vec<Vertex>,
    pub indices: Vec<u32>,
    pub texture: Texture,
    /// Model coordinates -> grip (xdev space) coordinates.
    pub grip_from_model: Mat4,
}

/// The SteamVR render model name for a Monado device name, if we know one:
/// Knuckles (Valve Index controllers), HTC Vive Trackers and Tundra Trackers.
/// Everything else (e.g. SlimeVR trackers) keeps its box.
pub fn model_name_for(device_name: &str) -> Option<&'static str> {
    let n = device_name.to_lowercase();
    if n.contains("knuckles") {
        if n.contains("left") {
            Some("valve_controller_knu_1_0_left")
        } else if n.contains("right") {
            Some("valve_controller_knu_1_0_right")
        } else {
            None
        }
    } else if n.contains("tundra") && n.contains("tracker") {
        // Shipped by Tundra Labs' SteamVR driver (drivers/tundra_labs).
        Some("tundra_tracker")
    } else if (n.contains("vive") || n.contains("htc")) && n.contains("tracker") {
        // The 2016 and 2018 trackers look alike and share one model;
        // the 3.0 is smaller and has its own.
        if n.contains("3.0") || n.contains("gen3") {
            Some("vr_tracker_vive_3_0")
        } else {
            Some("vr_tracker_vive_1_0")
        }
    } else {
        None
    }
}

/// Folders to search, in order: `extra` (from `--model-dir`), then
/// `$XDG_DATA_HOME/xdevviz/models`, then the SteamVR install's render model
/// folders (`$STEAMVR_PATH` or Steam's default library).
pub fn search_roots(extra: &[PathBuf]) -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = extra.to_vec();
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let data_home = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| home.as_ref().map(|h| h.join(".local/share")));
    if let Some(d) = &data_home {
        roots.push(d.join("xdevviz/models"));
    }

    let mut steamvr: Vec<PathBuf> = vec![];
    if let Some(p) = std::env::var_os("STEAMVR_PATH") {
        steamvr.push(PathBuf::from(p));
    }
    // Steam installs under ~/.local/share/Steam whatever XDG_DATA_HOME says.
    if let Some(h) = &home {
        steamvr.push(h.join(".local/share/Steam/steamapps/common/SteamVR"));
        steamvr.push(h.join(".steam/steam/steamapps/common/SteamVR"));
    }
    for s in steamvr {
        if !s.is_dir() {
            continue;
        }
        roots.push(s.join("resources/rendermodels"));
        // Driver-specific models (Knuckles live in drivers/indexcontroller).
        if let Ok(drivers) = std::fs::read_dir(s.join("drivers")) {
            let mut dirs: Vec<PathBuf> = drivers
                .flatten()
                .map(|e| e.path().join("resources/rendermodels"))
                .filter(|p| p.is_dir())
                .collect();
            dirs.sort();
            roots.extend(dirs);
        }
    }
    roots
}

/// The first `<root>/<name>/<name>.obj` that exists.
pub fn find(roots: &[PathBuf], name: &str) -> Option<PathBuf> {
    roots
        .iter()
        .map(|r| r.join(name).join(format!("{name}.obj")))
        .find(|p| p.is_file())
}

/// Loads an OBJ, its diffuse texture, and the grip offset from the JSON next
/// to it.
pub fn load(obj_path: &Path) -> Result<ModelData> {
    let dir = obj_path.parent().unwrap_or(Path::new("."));
    let (meshes, materials) = tobj::load_obj(
        obj_path,
        &tobj::LoadOptions {
            single_index: true,
            triangulate: true,
            ..Default::default()
        },
    )
    .with_context(|| format!("reading {}", obj_path.display()))?;
    let materials = materials.unwrap_or_default();

    let mut vertices = vec![];
    let mut indices = vec![];
    let mut texture_file = None;
    for m in &meshes {
        let mesh = &m.mesh;
        let base = vertices.len() as u32;
        let count = mesh.positions.len() / 3;
        let normals = if mesh.normals.len() == mesh.positions.len() {
            mesh.normals.clone()
        } else {
            smooth_normals(&mesh.positions, &mesh.indices)
        };
        for i in 0..count {
            let uv = if mesh.texcoords.len() >= 2 * (i + 1) {
                // OBJ's v goes up from the bottom of the image; Vulkan's
                // texture rows go down from the top.
                [mesh.texcoords[2 * i], 1.0 - mesh.texcoords[2 * i + 1]]
            } else {
                [0.0, 0.0]
            };
            vertices.push(Vertex {
                pos: [
                    mesh.positions[3 * i],
                    mesh.positions[3 * i + 1],
                    mesh.positions[3 * i + 2],
                ],
                normal: [normals[3 * i], normals[3 * i + 1], normals[3 * i + 2]],
                uv,
            });
        }
        indices.extend(mesh.indices.iter().map(|i| base + i));
        if texture_file.is_none() {
            texture_file = mesh
                .material_id
                .and_then(|id| materials.get(id))
                .and_then(|mat| mat.diffuse_texture.clone());
        }
    }
    if indices.is_empty() {
        bail!("{} has no triangles", obj_path.display());
    }

    let texture = match texture_file {
        Some(file) => {
            let path = dir.join(file.trim());
            load_png(&path).with_context(|| format!("reading texture {}", path.display()))?
        }
        // No texture: plain light grey, so the model is still visible.
        None => Texture {
            width: 1,
            height: 1,
            rgba: vec![200, 200, 200, 255],
        },
    };

    let grip_from_model = match std::fs::read_to_string(obj_path.with_extension("json")) {
        Ok(json) => grip_offset(&json)
            .with_context(|| format!("reading the grip component of {}", obj_path.display()))?
            .map_or(Mat4::IDENTITY, |offset| offset.inverse()),
        Err(_) => Mat4::IDENTITY,
    };

    Ok(ModelData {
        vertices,
        indices,
        texture,
        grip_from_model,
    })
}

/// The `components.grip.component_local` transform of a SteamVR render model
/// JSON (grip frame in model coordinates), if present.
fn grip_offset(json: &str) -> Result<Option<Mat4>> {
    // Only the first JSON value: some of Valve's files (the Vive tracker
    // models) end with a stray extra `}`, which a strict parse rejects.
    let v: serde_json::Value = serde_json::Deserializer::from_str(json)
        .into_iter()
        .next()
        .context("empty JSON")??;
    let Some(local) = v.pointer("/components/grip/component_local") else {
        return Ok(None);
    };
    let vec3 = |key: &str| -> Result<Vec3> {
        let a = local
            .get(key)
            .and_then(|x| x.as_array())
            .filter(|a| a.len() == 3)
            .with_context(|| format!("'{key}' is not a 3-number array"))?;
        let f = |i: usize| a[i].as_f64().map(|x| x as f32).context("not a number");
        Ok(Vec3::new(f(0)?, f(1)?, f(2)?))
    };
    let origin = vec3("origin")?;
    let deg = vec3("rotate_xyz")?;
    Ok(Some(Mat4::from_rotation_translation(
        euler_zyx(deg),
        origin,
    )))
}

/// Monado's `math_quat_from_euler_angles`: `Rz * Ry * Rx` (degrees here).
fn euler_zyx(deg: Vec3) -> Quat {
    Quat::from_rotation_z(deg.z.to_radians())
        * Quat::from_rotation_y(deg.y.to_radians())
        * Quat::from_rotation_x(deg.x.to_radians())
}

/// Per-vertex normals averaged from the faces, for OBJs that have none.
fn smooth_normals(positions: &[f32], indices: &[u32]) -> Vec<f32> {
    let p = |i: u32| {
        let i = i as usize * 3;
        Vec3::new(positions[i], positions[i + 1], positions[i + 2])
    };
    let mut acc = vec![Vec3::ZERO; positions.len() / 3];
    for t in indices.chunks_exact(3) {
        let n = (p(t[1]) - p(t[0])).cross(p(t[2]) - p(t[0]));
        for &i in t {
            acc[i as usize] += n;
        }
    }
    acc.iter()
        .flat_map(|n| n.normalize_or(Vec3::Y).to_array())
        .collect()
}

fn load_png(path: &Path) -> Result<Texture> {
    let mut decoder = png::Decoder::new(BufReader::new(File::open(path)?));
    // Palette -> RGB, 16-bit -> 8-bit, so only the 4 cases below remain.
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info()?;
    let mut buf = vec![0; reader.output_buffer_size().context("image too large")?];
    let info = reader.next_frame(&mut buf)?;
    let px = &buf[..info.buffer_size()];
    let rgba = match info.color_type {
        png::ColorType::Rgba => px.to_vec(),
        png::ColorType::Rgb => px
            .chunks_exact(3)
            .flat_map(|c| [c[0], c[1], c[2], 255])
            .collect(),
        png::ColorType::GrayscaleAlpha => px
            .chunks_exact(2)
            .flat_map(|c| [c[0], c[0], c[0], c[1]])
            .collect(),
        png::ColorType::Grayscale => px.iter().flat_map(|&g| [g, g, g, 255]).collect(),
        other => bail!("unsupported PNG color type {other:?}"),
    };
    Ok(Texture {
        width: info.width,
        height: info.height,
        rgba,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn knuckles_names() {
        assert_eq!(
            model_name_for("Valve Knuckles Left"),
            Some("valve_controller_knu_1_0_left")
        );
        assert_eq!(
            model_name_for("Valve Knuckles Right"),
            Some("valve_controller_knu_1_0_right")
        );
        assert_eq!(model_name_for("SlimeVR Virtual Tracker"), None);
        assert_eq!(model_name_for("SolarXR Tracker \"Hip\""), None);
    }

    #[test]
    fn tracker_names() {
        // steamvr_lh: "<manufacturer> <model number>".
        for (name, model) in [
            ("HTC VIVE Tracker 3.0 MV", "vr_tracker_vive_3_0"),
            ("HTC VIVE Tracker Pro MV", "vr_tracker_vive_1_0"),
            ("HTC Vive. Tracker MV", "vr_tracker_vive_1_0"),
            ("Tundra Labs Tundra Tracker", "tundra_tracker"),
            // Monado's own vive / survive drivers.
            ("Vive Tracker Gen1 (vive)", "vr_tracker_vive_1_0"),
            ("Vive Tracker Gen2 (libsurvive)", "vr_tracker_vive_1_0"),
            ("Vive Tracker Gen3 (libsurvive)", "vr_tracker_vive_3_0"),
            ("Tundra Tracker Gen3 (vive)", "tundra_tracker"),
        ] {
            assert_eq!(model_name_for(name), Some(model), "{name}");
        }
    }

    #[test]
    fn grip_offset_tolerates_trailing_junk() {
        // Shape of Valve's vr_tracker_vive_3_0.json: no grip, one `}` too many.
        let json = "{\"components\": {\"body\": {}}}\r\n}\r\n";
        assert!(grip_offset(json).unwrap().is_none());
    }

    /// Needs SteamVR (with the htc and tundra_labs drivers):
    /// `cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn loads_local_steamvr_trackers() {
        let roots = search_roots(&[]);
        for name in [
            "vr_tracker_vive_1_0",
            "vr_tracker_vive_3_0",
            "tundra_tracker",
        ] {
            let path = find(&roots, name).expect("model not found");
            let m = load(&path).unwrap();
            assert_eq!(m.grip_from_model, Mat4::IDENTITY, "{name}");
            let (lo, hi) = m.vertices.iter().fold(
                (Vec3::splat(f32::MAX), Vec3::splat(f32::MIN)),
                |(lo, hi), v| (lo.min(Vec3::from(v.pos)), hi.max(Vec3::from(v.pos))),
            );
            println!("{name}: {} tris, bounds {lo} .. {hi}", m.indices.len() / 3);
            // Tracker-sized: a few centimetres, not metres or millimetres.
            let size = (hi - lo).max_element();
            assert!(size > 0.03 && size < 0.15, "{name}: {size}");
        }
    }

    /// Needs SteamVR installed: `cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn loads_local_steamvr_knuckles() {
        let roots = search_roots(&[]);
        for name in [
            "valve_controller_knu_1_0_left",
            "valve_controller_knu_1_0_right",
        ] {
            let path = find(&roots, name).expect("model not found");
            let m = load(&path).unwrap();
            assert!(
                m.texture.width >= 512
                    && m.texture.rgba.len() as u32 == m.texture.width * m.texture.height * 4
            );
            // In grip coordinates the hand-held part surrounds the origin:
            // the grip must lie inside the model's bounding box.
            let (lo, hi) = m.vertices.iter().fold(
                (Vec3::splat(f32::MAX), Vec3::splat(f32::MIN)),
                |(lo, hi), v| {
                    let p = m.grip_from_model.transform_point3(Vec3::from(v.pos));
                    (lo.min(p), hi.max(p))
                },
            );
            println!(
                "{name}: {} tris, grip-space bounds {lo} .. {hi}",
                m.indices.len() / 3
            );
            assert!(lo.cmplt(Vec3::ZERO).all() && hi.cmpgt(Vec3::ZERO).all());
        }
    }

    #[test]
    fn grip_offset_matches_monado_index_grip() {
        // The left Knuckles JSON's grip component.
        let json = r#"{"components": {"grip": {"component_local": {
            "origin": [0.0, -0.015, 0.13], "rotate_xyz": [15.392, -2.071, 0.303]}}}}"#;
        let m = grip_offset(json).unwrap().unwrap();
        // Translation as in Monado's vive_poses.c.
        assert!((m.w_axis.truncate() - Vec3::new(0.0, -0.015, 0.13)).length() < 1e-6);
        // Mostly a ~15.4 degree tilt about X: the grip's forward (-Z) tips up.
        let fwd = m.transform_vector3(-Vec3::Z);
        assert!(fwd.y > 0.25 && fwd.y < 0.28, "{fwd}");
        assert!(grip_offset(r#"{"components": {}}"#).unwrap().is_none());
    }
}
