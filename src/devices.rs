//! What to draw for each Monado device, and how it should look.
//!
//! The rules come from `xdevviz-probe` runs on real hardware (Lighthouse
//! Knuckles and SlimeVR trackers through Monado's `steamvr_lh` driver):
//! * A hidden Lighthouse controller never becomes *invalid*. It drops to
//!   valid-but-not-tracked (`Ov--Pv--`) and keeps reporting its last pose.
//!   So "not tracked" is what we fade on, not "not valid".
//! * The flags can lie: a controller once claimed fully tracked while its
//!   pose drifted ~8 m away. So anything implausibly far from the head is
//!   treated as lost, whatever the flags say.
//! * SlimeVR virtual trackers always report fully tracked.
//! * The HMD is in the list too (e.g. `Pimax REF-HMD`) and must not be drawn
//!   around your own head.

use std::time::{Duration, Instant};

use glam::{Mat4, Quat, Vec3};
use openxr as xr;

use crate::gfx::BoxInstance;

/// Farther than this from the head = lost, even if "tracked". Generous for
/// feet and outstretched arms, far below the 8 m drift seen in the log.
pub const MAX_DISTANCE_FROM_HEAD: f32 = 2.5;
/// Not tracked for longer than this = hidden.
pub const HIDE_UNTRACKED_AFTER: Duration = Duration::from_secs(10);
/// A device whose position stays this close to the eyes' midpoint is the HMD.
const HMD_MATCH_DISTANCE: f32 = 0.05;
/// ...for this many consecutive frames.
const HMD_MATCH_FRAMES: u32 = 10;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Controller,
    Tracker,
    Other,
}

/// Device kind from Monado's device name. XR_MNDX_xdev_space doesn't expose
/// device roles, so the name is all we have.
pub fn classify(name: &str) -> Kind {
    let n = name.to_ascii_lowercase();
    if n.contains("controller") || n.contains("knuckles") {
        Kind::Controller
    } else if n.contains("tracker") {
        Kind::Tracker
    } else {
        Kind::Other
    }
}

/// How a device should be drawn this frame.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Look {
    /// Position and orientation tracked right now.
    Tracked,
    /// Valid but not tracked (e.g. a covered controller), for this long.
    Untracked(Duration),
    Hidden(Hidden),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hidden {
    /// Never had a valid pose.
    NeverValid,
    /// Pose not valid right now.
    Invalid,
    /// Implausibly far from the head: drifting, whatever the flags say.
    TooFar,
    /// Not tracked for longer than [`HIDE_UNTRACKED_AFTER`].
    UntrackedTooLong,
}

/// Per-device memory between frames.
#[derive(Debug, Default)]
pub struct TrackState {
    first_seen: Option<Instant>,
    last_tracked: Option<Instant>,
    ever_valid: bool,
    hmd_frames: u32,
    is_hmd: bool,
}

impl TrackState {
    /// Decides how the device looks, given its location flags and its
    /// distance from the head (None if the head pose isn't known).
    pub fn update(
        &mut self,
        flags: xr::SpaceLocationFlags,
        distance_from_head: Option<f32>,
        now: Instant,
    ) -> Look {
        let first_seen = *self.first_seen.get_or_insert(now);
        let valid = flags.contains(
            xr::SpaceLocationFlags::POSITION_VALID | xr::SpaceLocationFlags::ORIENTATION_VALID,
        );
        if !valid {
            return Look::Hidden(if self.ever_valid {
                Hidden::Invalid
            } else {
                Hidden::NeverValid
            });
        }
        self.ever_valid = true;

        if distance_from_head.is_some_and(|d| d > MAX_DISTANCE_FROM_HEAD) {
            return Look::Hidden(Hidden::TooFar);
        }
        let tracked = flags.contains(
            xr::SpaceLocationFlags::POSITION_TRACKED | xr::SpaceLocationFlags::ORIENTATION_TRACKED,
        );
        if tracked {
            self.last_tracked = Some(now);
            return Look::Tracked;
        }
        let since = now.duration_since(self.last_tracked.unwrap_or(first_seen));
        if since > HIDE_UNTRACKED_AFTER {
            Look::Hidden(Hidden::UntrackedTooLong)
        } else {
            Look::Untracked(since)
        }
    }

    /// Feeds the HMD detector: the device whose position matches the eyes'
    /// midpoint for several frames in a row is the headset. Once detected it
    /// stays detected, so a controller briefly held to your face never
    /// vanishes, and the HMD never flickers into view.
    pub fn observe_hmd(&mut self, distance_from_head: Option<f32>) -> bool {
        if !self.is_hmd {
            if distance_from_head.is_some_and(|d| d < HMD_MATCH_DISTANCE) {
                self.hmd_frames += 1;
                self.is_hmd = self.hmd_frames >= HMD_MATCH_FRAMES;
            } else {
                self.hmd_frames = 0;
            }
        }
        self.is_hmd
    }
}

/// Box sizes in meters: (width x, height y, depth z) of the body.
fn body_size(kind: Kind) -> Vec3 {
    match kind {
        // Elongated along Z, the grip tube axis of an OpenXR grip pose.
        Kind::Controller => Vec3::new(0.04, 0.04, 0.13),
        // A flat puck, roughly a SlimeVR tracker.
        Kind::Tracker => Vec3::new(0.06, 0.06, 0.025),
        Kind::Other => Vec3::splat(0.05),
    }
}

fn body_color(kind: Kind) -> [f32; 3] {
    match kind {
        Kind::Controller => [0.35, 0.8, 1.0],
        Kind::Tracker => [0.7, 0.45, 1.0],
        Kind::Other => [0.85, 0.85, 0.85],
    }
}

/// User-adjustable look (command-line flags).
#[derive(Clone, Copy, Debug)]
pub struct Style {
    /// Multiplies every size (bodies and gizmos).
    pub scale: f32,
    /// Draw the X/Y/Z axis gizmo on tracked devices.
    pub gizmo: bool,
}

impl Default for Style {
    fn default() -> Self {
        Self {
            scale: 1.0,
            gizmo: true,
        }
    }
}

const GIZMO_LENGTH: f32 = 0.08;
const GIZMO_THICKNESS: f32 = 0.005;

/// The device's frame in base space, scaled by `--scale`. Scaling the
/// frame scales the body (box or model), the gizmo and its offsets together.
pub fn device_frame(pose: xr::Posef, style: &Style) -> Mat4 {
    let rotation = Quat::from_xyzw(
        pose.orientation.x,
        pose.orientation.y,
        pose.orientation.z,
        pose.orientation.w,
    );
    let position = Vec3::new(pose.position.x, pose.position.y, pose.position.z);
    Mat4::from_scale_rotation_translation(Vec3::splat(style.scale), rotation, position)
}

/// How a device drawn with a 3D model (`--models`) is tinted: an RGB
/// multiplier with straight alpha, and how grey (0..1) to make the texture.
/// `None` while hidden. Tracked models are solid; untracked ones become a
/// grey see-through ghost, like the untracked boxes.
pub fn model_tint(look: Look) -> Option<([f32; 4], f32)> {
    match look {
        Look::Tracked => Some(([1.0; 4], 0.0)),
        Look::Untracked(_) => Some(([1.0, 1.0, 1.0, 0.3], 1.0)),
        Look::Hidden(_) => None,
    }
}

/// The gizmo alone, for devices whose body is a model.
pub fn gizmo_boxes(pose: xr::Posef, look: Look, style: &Style) -> Vec<BoxInstance> {
    if look == Look::Tracked && style.gizmo {
        gizmo(device_frame(pose, style)).to_vec()
    } else {
        vec![]
    }
}

fn gizmo(device: Mat4) -> [BoxInstance; 3] {
    [
        (Vec3::X, [1.0, 0.2, 0.2, 1.0]),
        (Vec3::Y, [0.2, 1.0, 0.2, 1.0]),
        (Vec3::Z, [0.25, 0.45, 1.0, 1.0]),
    ]
    .map(|(axis, color)| {
        // A thin box from the origin out along the axis.
        let size = Vec3::splat(GIZMO_THICKNESS) + axis * (GIZMO_LENGTH - GIZMO_THICKNESS);
        let model =
            device * Mat4::from_translation(axis * GIZMO_LENGTH * 0.5) * Mat4::from_scale(size);
        BoxInstance::new(model, color, 0.0)
    })
}

/// The boxes for one device: its body, plus a red/green/blue X/Y/Z axis
/// gizmo while it's tracked. Untracked devices are grey and see-through,
/// without the gizmo (its orientation is stale anyway).
pub fn boxes(kind: Kind, pose: xr::Posef, look: Look, style: &Style) -> Vec<BoxInstance> {
    let device = device_frame(pose, style);
    let (color, alpha, gizmo_on) = match look {
        Look::Tracked => (body_color(kind), 0.85, style.gizmo),
        Look::Untracked(_) => ([0.6, 0.6, 0.6], 0.3, false),
        Look::Hidden(_) => return vec![],
    };
    let [r, g, b] = color;
    let mut out = vec![BoxInstance::new(
        device * Mat4::from_scale(body_size(kind)),
        [r, g, b, alpha],
        1.0,
    )];
    if gizmo_on {
        out.extend(gizmo(device));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use xr::SpaceLocationFlags as F;

    fn all() -> F {
        F::POSITION_VALID | F::ORIENTATION_VALID | F::POSITION_TRACKED | F::ORIENTATION_TRACKED
    }
    fn valid_only() -> F {
        F::POSITION_VALID | F::ORIENTATION_VALID
    }

    #[test]
    fn classifies_users_devices() {
        assert_eq!(classify("Valve Knuckles Left"), Kind::Controller);
        assert_eq!(classify("SlimeVR Virtual Tracker"), Kind::Tracker);
        assert_eq!(classify("SolarXR Tracker \"Hip\""), Kind::Tracker);
        assert_eq!(classify("Pimax REF-HMD"), Kind::Other);
    }

    #[test]
    fn covered_controller_fades_then_hides() {
        // The probe's covered Knuckle: Ov--Pv-- with a frozen pose.
        let t0 = Instant::now();
        let mut s = TrackState::default();
        assert_eq!(s.update(all(), Some(0.5), t0), Look::Tracked);
        let t1 = t0 + Duration::from_secs(3);
        assert_eq!(
            s.update(valid_only(), Some(0.5), t1),
            Look::Untracked(Duration::from_secs(3))
        );
        let t2 = t0 + HIDE_UNTRACKED_AFTER + Duration::from_secs(1);
        assert_eq!(
            s.update(valid_only(), Some(0.5), t2),
            Look::Hidden(Hidden::UntrackedTooLong)
        );
        // Seen again: back to normal right away.
        assert_eq!(s.update(all(), Some(0.5), t2), Look::Tracked);
    }

    #[test]
    fn drifting_controller_is_hidden_despite_tracked_flags() {
        // The probe's right Knuckle: "OvOtPvPt" while ~8 m away.
        let mut s = TrackState::default();
        assert_eq!(
            s.update(all(), Some(8.0), Instant::now()),
            Look::Hidden(Hidden::TooFar)
        );
    }

    #[test]
    fn invalid_poses_are_hidden() {
        let now = Instant::now();
        let mut s = TrackState::default();
        assert_eq!(
            s.update(F::EMPTY, None, now),
            Look::Hidden(Hidden::NeverValid)
        );
        s.update(all(), Some(1.0), now);
        assert_eq!(s.update(F::EMPTY, None, now), Look::Hidden(Hidden::Invalid));
    }

    #[test]
    fn hmd_detection_needs_consecutive_frames_and_sticks() {
        let mut s = TrackState::default();
        for _ in 0..HMD_MATCH_FRAMES - 1 {
            assert!(!s.observe_hmd(Some(0.01)));
        }
        // A miss resets the count (a controller passing your face).
        assert!(!s.observe_hmd(Some(0.5)));
        for _ in 0..HMD_MATCH_FRAMES - 1 {
            s.observe_hmd(Some(0.01));
        }
        assert!(s.observe_hmd(Some(0.01)));
        // Sticky.
        assert!(s.observe_hmd(Some(1.0)));
    }

    #[test]
    fn tracked_device_gets_body_and_gizmo_untracked_only_body() {
        let pose = xr::Posef::IDENTITY;
        let s = Style::default();
        assert_eq!(boxes(Kind::Controller, pose, Look::Tracked, &s).len(), 4);
        assert_eq!(
            boxes(Kind::Controller, pose, Look::Untracked(Duration::ZERO), &s).len(),
            1
        );
        assert!(boxes(Kind::Tracker, pose, Look::Hidden(Hidden::TooFar), &s).is_empty());
        let no_gizmo = Style { gizmo: false, ..s };
        assert_eq!(
            boxes(Kind::Controller, pose, Look::Tracked, &no_gizmo).len(),
            1
        );
    }

    #[test]
    fn model_devices_get_only_the_gizmo() {
        let pose = xr::Posef::IDENTITY;
        let s = Style::default();
        assert_eq!(gizmo_boxes(pose, Look::Tracked, &s).len(), 3);
        assert!(gizmo_boxes(pose, Look::Untracked(Duration::ZERO), &s).is_empty());
        assert!(model_tint(Look::Hidden(Hidden::Invalid)).is_none());
        assert_eq!(model_tint(Look::Untracked(Duration::ZERO)).unwrap().1, 1.0);
    }

    #[test]
    fn scale_scales_the_body() {
        let pose = xr::Posef::IDENTITY;
        let size = |scale| {
            let b = boxes(
                Kind::Tracker,
                pose,
                Look::Tracked,
                &Style {
                    scale,
                    gizmo: false,
                },
            )[0];
            Mat4::from_cols_array(&b.model).x_axis.length()
        };
        assert!((size(2.0) / size(1.0) - 2.0).abs() < 1e-5);
    }
}
