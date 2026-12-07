//! OpenXR <-> glam conversions and the per-eye projection matrix.
//!
//! Conventions:
//! * OpenXR spaces are right-handed, +Y up, -Z forward, in meters.
//! * Vulkan clip space has +Y pointing *down* and depth in 0..1. The
//!   projection below folds that flip in, so world "up" ends up at the top of
//!   the swapchain image (OpenXR Vulkan images have their origin top-left).

use glam::{Mat4, Quat, Vec3, Vec4};
use openxr as xr;

/// Near/far planes in meters. The overlay only draws things within arm's or
/// room's reach, so these are generous.
pub const NEAR: f32 = 0.05;
pub const FAR: f32 = 100.0;

pub fn vec3(v: xr::Vector3f) -> Vec3 {
    Vec3::new(v.x, v.y, v.z)
}

pub fn quat(q: xr::Quaternionf) -> Quat {
    Quat::from_xyzw(q.x, q.y, q.z, q.w)
}

/// The rigid transform "pose space -> base space" as a matrix.
pub fn pose_to_mat4(p: xr::Posef) -> Mat4 {
    Mat4::from_rotation_translation(quat(p.orientation), vec3(p.position))
}

/// Perspective projection for one eye, from OpenXR's asymmetric field of view
/// (four half-angles in radians; left and down are negative).
///
/// Maps eye-space z = -near to depth 0 and z = -far to depth 1, the top of the
/// view (tan(angle_up)) to clip y = -1 (top row in Vulkan), and the left edge
/// to clip x = -1.
pub fn projection(fov: xr::Fovf, near: f32, far: f32) -> Mat4 {
    let l = fov.angle_left.tan();
    let r = fov.angle_right.tan();
    let u = fov.angle_up.tan();
    let d = fov.angle_down.tan();
    let w = r - l;
    // d - u is negative: this is the Vulkan Y flip.
    let h = d - u;
    Mat4::from_cols(
        Vec4::new(2.0 / w, 0.0, 0.0, 0.0),
        Vec4::new(0.0, 2.0 / h, 0.0, 0.0),
        Vec4::new((r + l) / w, (d + u) / h, -far / (far - near), -1.0),
        Vec4::new(0.0, 0.0, -(far * near) / (far - near), 0.0),
    )
}

/// World (base space) -> clip space for one eye.
pub fn view_projection(view: &xr::View) -> Mat4 {
    projection(view.fov, NEAR, FAR) * pose_to_mat4(view.pose).inverse()
}

/// Horizontal forward direction of an orientation: -Z rotated, with the
/// vertical part removed. Falls back to -Z when looking straight up or down.
pub fn flat_forward(q: Quat) -> Vec3 {
    let f = q * Vec3::NEG_Z;
    let flat = Vec3::new(f.x, 0.0, f.z);
    flat.try_normalize().unwrap_or(Vec3::NEG_Z)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fov(l: f32, r: f32, u: f32, d: f32) -> xr::Fovf {
        xr::Fovf {
            angle_left: l.to_radians(),
            angle_right: r.to_radians(),
            angle_up: u.to_radians(),
            angle_down: d.to_radians(),
        }
    }

    fn ndc(m: Mat4, p: Vec3) -> Vec3 {
        let c = m * p.extend(1.0);
        c.truncate() / c.w
    }

    fn close(a: Vec3, b: Vec3) -> bool {
        (a - b).abs().max_element() < 1e-4
    }

    #[test]
    fn projection_maps_frustum_edges() {
        let m = projection(fov(-45.0, 45.0, 45.0, -45.0), NEAR, FAR);
        // Straight ahead on the near plane: center, depth 0.
        assert!(close(ndc(m, Vec3::new(0.0, 0.0, -NEAR)), Vec3::ZERO));
        // Far plane: depth 1.
        assert!(close(
            ndc(m, Vec3::new(0.0, 0.0, -FAR)),
            Vec3::new(0.0, 0.0, 1.0)
        ));
        // Up edge -> clip y = -1 (top row in Vulkan); right edge -> x = +1.
        let p = ndc(m, Vec3::new(1.0, 1.0, -1.0));
        assert!((p.x - 1.0).abs() < 1e-4 && (p.y + 1.0).abs() < 1e-4);
    }

    #[test]
    fn projection_handles_asymmetric_fov() {
        // Pimax-like canted eye: much wider on one side.
        let f = fov(-60.0, 30.0, 40.0, -50.0);
        let m = projection(f, NEAR, FAR);
        let left_edge = Vec3::new(f.angle_left.tan(), 0.0, -1.0);
        let down_edge = Vec3::new(0.0, f.angle_down.tan(), -1.0);
        assert!((ndc(m, left_edge).x + 1.0).abs() < 1e-4);
        assert!((ndc(m, down_edge).y - 1.0).abs() < 1e-4);
    }

    #[test]
    fn view_projection_uses_inverse_eye_pose() {
        // Eye 1 m up, looking down -Z: a point 2 m ahead at eye height is centered.
        let view = xr::View {
            pose: xr::Posef {
                orientation: xr::Quaternionf::IDENTITY,
                position: xr::Vector3f {
                    x: 0.0,
                    y: 1.0,
                    z: 0.0,
                },
            },
            fov: fov(-45.0, 45.0, 45.0, -45.0),
        };
        let p = ndc(view_projection(&view), Vec3::new(0.0, 1.0, -2.0));
        assert!(p.x.abs() < 1e-4 && p.y.abs() < 1e-4);
    }

    #[test]
    fn flat_forward_ignores_pitch() {
        let q = Quat::from_rotation_y(90f32.to_radians()) * Quat::from_rotation_x(0.5);
        // Yaw +90 deg (counter-clockwise from above) turns -Z into -X.
        assert!(close(flat_forward(q), Vec3::NEG_X));
        let up = Quat::from_rotation_x(90f32.to_radians());
        assert!(close(flat_forward(up), Vec3::NEG_Z));
    }
}
