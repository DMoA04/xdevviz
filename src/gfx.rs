//! Vulkan for the overlay: device creation through OpenXR, a swapchain-backed
//! render target, and the renderer (instanced boxes plus optional models).
//!
//! Why the Vulkan instance and device are created *through* OpenXR
//! (XR_KHR_vulkan_enable2): the runtime has to share images with us, so it
//! gets to pick the GPU and add the instance/device extensions it needs
//! (external memory, semaphores, ...). `xrCreateVulkanInstanceKHR` and
//! `xrCreateVulkanDeviceKHR` wrap the normal Vulkan calls and do exactly that.
//!
//! Structure follows the `openxr` crate's `examples/vulkan.rs` (MIT OR
//! Apache-2.0): multiview, one render pass, plus a depth buffer and a
//! textured mesh pipeline for `--models`.

use std::io::Cursor;

use anyhow::{anyhow, bail, Context, Result};
use ash::vk::{self, Handle};
use glam::Mat4;
use openxr as xr;

use crate::models::{ModelData, Texture, Vertex};

/// Vulkan 1.1 makes multiview core, which renders both eyes in one pass.
const VK_TARGET: u32 = vk::make_api_version(0, 1, 1, 0);

/// Frames that may be in flight on the GPU at once.
const FRAMES_IN_FLIGHT: usize = 2;

pub const VIEW_COUNT: u32 = 2;

/// Swapchain formats we can render to, best first. Both have alpha (needed
/// for a see-through overlay) and are sRGB, so the GPU converts our linear
/// shader output on write and the compositor converts back when sampling.
const PREFERRED_FORMATS: [vk::Format; 2] = [vk::Format::R8G8B8A8_SRGB, vk::Format::B8G8R8A8_SRGB];

/// Vulkan instance + device made via OpenXR. Destroyed on drop, so it must
/// outlive the OpenXR session and everything created from it.
pub struct Gpu {
    _entry: ash::Entry,
    pub instance: ash::Instance,
    pub physical_device: vk::PhysicalDevice,
    pub device: ash::Device,
    pub queue_family: u32,
    pub queue: vk::Queue,
}

impl Gpu {
    /// The XR instance must have XR_KHR_vulkan_enable2 enabled.
    pub fn new(xr_instance: &xr::Instance, system: xr::SystemId) -> Result<Self> {
        let reqs = xr_instance
            .graphics_requirements::<xr::Vulkan>(system)
            .context("xrGetVulkanGraphicsRequirements2KHR")?;
        let target = xr::Version::new(1, 1, 0);
        if target < reqs.min_api_version_supported
            || target.major() > reqs.max_api_version_supported.major()
        {
            bail!(
                "runtime wants Vulkan {}..{}, we target 1.1",
                reqs.min_api_version_supported,
                reqs.max_api_version_supported
            );
        }

        // SAFETY: loads the system libvulkan.so.
        let entry = unsafe { ash::Entry::load() }.context("loading libvulkan")?;
        // SAFETY: from here on, valid handles are passed to the functions that
        // created them, as in the openxr crate's Vulkan example.
        unsafe {
            let gipa = std::mem::transmute::<
                vk::PFN_vkGetInstanceProcAddr,
                xr::sys::platform::VkGetInstanceProcAddr,
            >(entry.static_fn().get_instance_proc_addr);

            let app_info = vk::ApplicationInfo::default()
                .application_name(c"xdevviz")
                .api_version(VK_TARGET);
            let raw_instance = xr_instance
                .create_vulkan_instance(
                    system,
                    gipa,
                    &vk::InstanceCreateInfo::default().application_info(&app_info) as *const _
                        as *const _,
                )
                .context("xrCreateVulkanInstanceKHR")?
                .map_err(|e| anyhow!("vkCreateInstance: {:?}", vk::Result::from_raw(e)))?;
            let instance =
                ash::Instance::load(entry.static_fn(), vk::Instance::from_raw(raw_instance as _));

            let physical_device = vk::PhysicalDevice::from_raw(
                xr_instance
                    .vulkan_graphics_device(system, instance.handle().as_raw() as _)
                    .context("xrGetVulkanGraphicsDevice2KHR")? as _,
            );
            let props = instance.get_physical_device_properties(physical_device);
            if props.api_version < VK_TARGET {
                instance.destroy_instance(None);
                bail!("the GPU OpenXR picked doesn't support Vulkan 1.1");
            }

            let Some(queue_family) = instance
                .get_physical_device_queue_family_properties(physical_device)
                .iter()
                .position(|q| q.queue_flags.contains(vk::QueueFlags::GRAPHICS))
            else {
                instance.destroy_instance(None);
                bail!("GPU has no graphics queue");
            };
            let queue_family = queue_family as u32;

            // Multiview is core in 1.1 but still optional: ask before relying
            // on it, so a GPU without it gets a clear error, not a failed
            // vkCreateDevice.
            let mut supported = vk::PhysicalDeviceMultiviewFeatures::default();
            instance.get_physical_device_features2(
                physical_device,
                &mut vk::PhysicalDeviceFeatures2::default().push_next(&mut supported),
            );
            if supported.multiview != vk::TRUE {
                instance.destroy_instance(None);
                bail!("the GPU OpenXR picked doesn't support Vulkan multiview");
            }

            let mut multiview = vk::PhysicalDeviceMultiviewFeatures {
                multiview: vk::TRUE,
                ..Default::default()
            };
            let queue_info = [vk::DeviceQueueCreateInfo::default()
                .queue_family_index(queue_family)
                .queue_priorities(&[1.0])];
            let device_info = vk::DeviceCreateInfo::default()
                .queue_create_infos(&queue_info)
                .push_next(&mut multiview);
            let raw_device = match xr_instance
                .create_vulkan_device(
                    system,
                    gipa,
                    physical_device.as_raw() as _,
                    &device_info as *const _ as *const _,
                )
                .context("xrCreateVulkanDeviceKHR")
                .and_then(|r| {
                    r.map_err(|e| anyhow!("vkCreateDevice: {:?}", vk::Result::from_raw(e)))
                }) {
                Ok(d) => d,
                Err(e) => {
                    instance.destroy_instance(None);
                    return Err(e);
                }
            };
            let device =
                ash::Device::load(instance.fp_v1_0(), vk::Device::from_raw(raw_device as _));
            let queue = device.get_device_queue(queue_family, 0);

            Ok(Self {
                _entry: entry,
                instance,
                physical_device,
                device,
                queue_family,
                queue,
            })
        }
    }

    /// What `xrCreateSession` needs to know about our Vulkan setup.
    pub fn session_create_info(&self) -> xr::vulkan::SessionCreateInfo {
        xr::vulkan::SessionCreateInfo {
            instance: self.instance.handle().as_raw() as _,
            physical_device: self.physical_device.as_raw() as _,
            device: self.device.handle().as_raw() as _,
            queue_family_index: self.queue_family,
            queue_index: 0,
        }
    }
}

impl Drop for Gpu {
    fn drop(&mut self) {
        // SAFETY: everything created from the device was destroyed before
        // this (the caller drops renderers/targets/session first).
        unsafe {
            let _ = self.device.device_wait_idle();
            self.device.destroy_device(None);
            self.instance.destroy_instance(None);
        }
    }
}

/// Picks the first of [`PREFERRED_FORMATS`] the runtime offers.
pub fn pick_swapchain_format(session: &xr::Session<xr::Vulkan>) -> Result<vk::Format> {
    let offered = session.enumerate_swapchain_formats()?;
    PREFERRED_FORMATS
        .into_iter()
        .find(|f| offered.contains(&(f.as_raw() as u32)))
        .ok_or_else(|| anyhow!("runtime offers no sRGB RGBA swapchain format: {offered:?}"))
}

/// One OpenXR swapchain (a 2-layer image array, one layer per eye) plus a
/// view and framebuffer per image.
pub struct Target {
    pub swapchain: xr::Swapchain<xr::Vulkan>,
    pub extent: vk::Extent2D,
    images: Vec<(vk::ImageView, vk::Framebuffer)>,
    raw_images: Vec<vk::Image>,
    /// One depth image shared by all swapchain images (depth is cleared at
    /// the start of every frame and never kept).
    depth: (vk::Image, vk::DeviceMemory, vk::ImageView),
    device: ash::Device,
}

impl Target {
    pub fn new(
        session: &xr::Session<xr::Vulkan>,
        renderer: &Renderer,
        width: u32,
        height: u32,
        readable: bool,
    ) -> Result<Self> {
        let mut usage =
            xr::SwapchainUsageFlags::COLOR_ATTACHMENT | xr::SwapchainUsageFlags::SAMPLED;
        if readable {
            // Only for `--self-test`, which copies a frame back to the CPU.
            usage |= xr::SwapchainUsageFlags::TRANSFER_SRC;
        }
        let swapchain = session.create_swapchain(&xr::SwapchainCreateInfo {
            create_flags: xr::SwapchainCreateFlags::EMPTY,
            usage_flags: usage,
            format: renderer.format.as_raw() as u32,
            sample_count: 1,
            width,
            height,
            face_count: 1,
            array_size: VIEW_COUNT,
            mip_count: 1,
        })?;
        let device = renderer.device.clone();
        let extent = vk::Extent2D { width, height };
        // SAFETY: owned by the Target and destroyed in its Drop.
        let depth = unsafe { renderer.depth_buffer(width, height)? };
        let mut target = Self {
            swapchain,
            extent,
            images: vec![],
            raw_images: vec![],
            depth,
            device,
        };
        for raw in target.swapchain.enumerate_images()? {
            target.raw_images.push(vk::Image::from_raw(raw));
            // SAFETY: the image belongs to our device (imported by the runtime).
            unsafe {
                let view = target.device.create_image_view(
                    &vk::ImageViewCreateInfo::default()
                        .image(vk::Image::from_raw(raw))
                        .view_type(vk::ImageViewType::TYPE_2D_ARRAY)
                        .format(renderer.format)
                        .subresource_range(vk::ImageSubresourceRange {
                            aspect_mask: vk::ImageAspectFlags::COLOR,
                            base_mip_level: 0,
                            level_count: 1,
                            base_array_layer: 0,
                            layer_count: VIEW_COUNT,
                        }),
                    None,
                )?;
                let fb = target.device.create_framebuffer(
                    &vk::FramebufferCreateInfo::default()
                        .render_pass(renderer.render_pass)
                        .attachments(&[view, target.depth.2])
                        .width(width)
                        .height(height)
                        .layers(1), // multiview addresses the layers itself
                    None,
                );
                match fb {
                    Ok(fb) => target.images.push((view, fb)),
                    Err(e) => {
                        target.device.destroy_image_view(view, None);
                        return Err(e.into());
                    }
                }
            }
        }
        Ok(target)
    }

    pub fn rect(&self) -> xr::Rect2Di {
        xr::Rect2Di {
            offset: xr::Offset2Di { x: 0, y: 0 },
            extent: xr::Extent2Di {
                width: self.extent.width as i32,
                height: self.extent.height as i32,
            },
        }
    }
}

impl Drop for Target {
    fn drop(&mut self) {
        // SAFETY: the GPU may still be reading these; wait first.
        unsafe {
            let _ = self.device.device_wait_idle();
            for (view, fb) in self.images.drain(..) {
                self.device.destroy_framebuffer(fb, None);
                self.device.destroy_image_view(view, None);
            }
            let (image, memory, view) = self.depth;
            self.device.destroy_image_view(view, None);
            self.device.destroy_image(image, None);
            self.device.free_memory(memory, None);
        }
    }
}

/// Maximum boxes per frame. A device is up to 4 boxes (body + 3 gizmo axes),
/// so this covers 64 devices; Monado's static device list is far smaller.
pub const MAX_INSTANCES: usize = 256;

/// One box as the vertex shader sees it (std430 layout, 96 bytes): a unit
/// cube transformed by `model`, tinted `color` (straight, not premultiplied,
/// alpha), with `edge` = how strongly to brighten the face borders (0..1).
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct BoxInstance {
    pub model: [f32; 16],
    pub color: [f32; 4],
    pub edge: f32,
    pub _pad: [f32; 3],
}

impl BoxInstance {
    pub fn new(model: Mat4, color: [f32; 4], edge: f32) -> Self {
        Self {
            model: model.to_cols_array(),
            color,
            edge,
            _pad: [0.0; 3],
        }
    }
}

/// Header of the per-frame storage buffer, followed by the instances.
#[repr(C)]
struct SceneHeader {
    view_proj: [[f32; 16]; 2],
}

const SCENE_BYTES: usize =
    std::mem::size_of::<SceneHeader>() + MAX_INSTANCES * std::mem::size_of::<BoxInstance>();

/// One frame in flight: command buffer, fence, and its own scene buffer
/// (host-visible and persistently mapped, so the CPU writes it directly).
/// Each frame needs its own buffer because the GPU may still be reading the
/// previous frame's while we fill the next.
struct FrameSlot {
    cmd: vk::CommandBuffer,
    fence: vk::Fence,
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    mapped: *mut u8,
    set: vk::DescriptorSet,
}

/// Most models that can be uploaded (each needs a texture descriptor).
const MAX_MODELS: usize = 16;

/// Format of model textures: sRGB, so sampling returns linear colors.
const TEXTURE_FORMAT: vk::Format = vk::Format::R8G8B8A8_SRGB;

/// A model uploaded with [`Renderer::upload_model`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MeshId(usize);

/// One model to draw: `model` maps model coordinates to base space, `tint`
/// is an RGB multiplier plus straight alpha, `grey` (0..1) blends the
/// texture toward flat grey (the untracked look).
#[derive(Clone, Copy, Debug)]
pub struct MeshDraw {
    pub mesh: MeshId,
    pub model: Mat4,
    pub tint: [f32; 4],
    pub grey: f32,
}

/// Push constants of the mesh shaders (96 bytes, under the guaranteed 128).
#[repr(C)]
struct MeshPush {
    model: [f32; 16],
    tint: [f32; 4],
    params: [f32; 4],
}

// The shaders read these with fixed strides and offsets (std430 storage
// buffer, push constants, vertex attributes), so a Rust-side change that
// moves them must fail the build, not draw garbage.
const _: () = {
    use std::mem::size_of;
    assert!(size_of::<BoxInstance>() == 96);
    assert!(size_of::<SceneHeader>() == 128);
    assert!(size_of::<MeshPush>() == 96);
    assert!(size_of::<Vertex>() == 32);
};

struct GpuMesh {
    vertex_buffer: vk::Buffer,
    vertex_memory: vk::DeviceMemory,
    index_buffer: vk::Buffer,
    index_memory: vk::DeviceMemory,
    index_count: u32,
    image: vk::Image,
    image_memory: vk::DeviceMemory,
    view: vk::ImageView,
    set: vk::DescriptorSet,
}

/// Fixed-function choices that differ between our pipelines.
struct PipelineDesc<'a> {
    vert: &'a [u8],
    frag: &'a [u8],
    layout: vk::PipelineLayout,
    bindings: &'a [vk::VertexInputBindingDescription],
    attributes: &'a [vk::VertexInputAttributeDescription],
    cull: vk::CullModeFlags,
    depth_write: bool,
    depth_op: vk::CompareOp,
    color_write: vk::ColorComponentFlags,
}

/// Draws the scene: opaque textured device models (`--models`) first, then
/// the instanced boxes (device bodies and gizmo axes) in one draw call, then
/// see-through models.
///
/// Depth: models are concave (the Knuckles' strap ring wraps around the
/// hand), so sorting whole objects isn't enough, and they get a real depth
/// buffer. Each model is drawn twice: a depth-only prepass, then a color pass
/// that only keeps the nearest surface (LESS_OR_EQUAL against the prepass).
/// That makes a see-through (faded or untracked) model look like a single
/// clean shell instead of showing its own inside faces. Boxes test against
/// that depth but don't write it; they stay sorted back to front on the CPU
/// for blending among themselves.
///
/// See-through models are drawn *after* the boxes. Their prepass writes
/// depth too, and boxes drawn later would fail the depth test behind them,
/// so a box behind a ghosted controller would vanish instead of showing
/// through. The trade-off: a box *in front of* a see-through model is drawn
/// first, so the ghost blends faintly over it.
pub struct Renderer {
    device: ash::Device,
    queue: vk::Queue,
    mem_props: vk::PhysicalDeviceMemoryProperties,
    pub format: vk::Format,
    depth_format: vk::Format,
    /// Whether the GPU can blit-filter TEXTURE_FORMAT (needed for mipmaps).
    blit_ok: bool,
    render_pass: vk::RenderPass,
    set_layout: vk::DescriptorSetLayout,
    desc_pool: vk::DescriptorPool,
    layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
    tex_set_layout: vk::DescriptorSetLayout,
    tex_pool: vk::DescriptorPool,
    sampler: vk::Sampler,
    mesh_layout: vk::PipelineLayout,
    mesh_prepass: vk::Pipeline,
    mesh_color: vk::Pipeline,
    meshes: Vec<GpuMesh>,
    pool: vk::CommandPool,
    slots: Vec<FrameSlot>,
    frame: usize,
    /// Premultiplied RGBA the image is cleared to each frame. Fully
    /// transparent normally; `--tint` makes it a faint haze to prove the
    /// compositor shows our layer at all.
    pub clear_color: [f32; 4],
}

impl Renderer {
    pub fn new(gpu: &Gpu, format: vk::Format) -> Result<Self> {
        let device = gpu.device.clone();
        let mem_props = unsafe {
            gpu.instance
                .get_physical_device_memory_properties(gpu.physical_device)
        };
        let features = |f| unsafe {
            gpu.instance
                .get_physical_device_format_properties(gpu.physical_device, f)
                .optimal_tiling_features
        };
        // D16 is required by the spec; D32 is nicer and near universal.
        let depth_format = [vk::Format::D32_SFLOAT, vk::Format::D16_UNORM]
            .into_iter()
            .find(|&f| features(f).contains(vk::FormatFeatureFlags::DEPTH_STENCIL_ATTACHMENT))
            .context("GPU has no usable depth format")?;
        let blit_ok = features(TEXTURE_FORMAT).contains(
            vk::FormatFeatureFlags::BLIT_SRC
                | vk::FormatFeatureFlags::BLIT_DST
                | vk::FormatFeatureFlags::SAMPLED_IMAGE_FILTER_LINEAR,
        );
        // SAFETY: standard object creation on a valid device. Objects created
        // before a failure are leaked on the error path; that only happens at
        // startup, right before the process exits.
        unsafe {
            // Both views in one pass (view mask 0b11).
            let view_mask = [0b11u32];
            let attachments = [
                vk::AttachmentDescription {
                    format,
                    samples: vk::SampleCountFlags::TYPE_1,
                    // Clear to fully transparent every frame: whatever we
                    // don't draw shows the layers below us.
                    load_op: vk::AttachmentLoadOp::CLEAR,
                    store_op: vk::AttachmentStoreOp::STORE,
                    initial_layout: vk::ImageLayout::UNDEFINED,
                    // OpenXR requires color swapchain images to be in
                    // COLOR_ATTACHMENT_OPTIMAL when released.
                    final_layout: vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
                    ..Default::default()
                },
                // Depth is only needed while drawing; never stored or shown.
                vk::AttachmentDescription {
                    format: depth_format,
                    samples: vk::SampleCountFlags::TYPE_1,
                    load_op: vk::AttachmentLoadOp::CLEAR,
                    store_op: vk::AttachmentStoreOp::DONT_CARE,
                    stencil_load_op: vk::AttachmentLoadOp::DONT_CARE,
                    stencil_store_op: vk::AttachmentStoreOp::DONT_CARE,
                    initial_layout: vk::ImageLayout::UNDEFINED,
                    final_layout: vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL,
                    ..Default::default()
                },
            ];
            let color_ref = [vk::AttachmentReference {
                attachment: 0,
                layout: vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
            }];
            let depth_ref = vk::AttachmentReference {
                attachment: 1,
                layout: vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL,
            };
            let subpasses = [vk::SubpassDescription::default()
                .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)
                .color_attachments(&color_ref)
                .depth_stencil_attachment(&depth_ref)];
            // One depth image is shared by both frames in flight, so the next
            // frame's depth clear must wait for the previous frame's tests.
            let stages = vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT
                | vk::PipelineStageFlags::EARLY_FRAGMENT_TESTS
                | vk::PipelineStageFlags::LATE_FRAGMENT_TESTS;
            let deps = [vk::SubpassDependency {
                src_subpass: vk::SUBPASS_EXTERNAL,
                dst_subpass: 0,
                src_stage_mask: stages,
                dst_stage_mask: stages,
                src_access_mask: vk::AccessFlags::DEPTH_STENCIL_ATTACHMENT_WRITE,
                dst_access_mask: vk::AccessFlags::COLOR_ATTACHMENT_WRITE
                    | vk::AccessFlags::DEPTH_STENCIL_ATTACHMENT_READ
                    | vk::AccessFlags::DEPTH_STENCIL_ATTACHMENT_WRITE,
                ..Default::default()
            }];
            let mut multiview = vk::RenderPassMultiviewCreateInfo::default()
                .view_masks(&view_mask)
                .correlation_masks(&view_mask);
            let render_pass = device.create_render_pass(
                &vk::RenderPassCreateInfo::default()
                    .attachments(&attachments)
                    .subpasses(&subpasses)
                    .dependencies(&deps)
                    .push_next(&mut multiview),
                None,
            )?;

            // set 0, binding 0: the scene storage buffer, read by the vertex
            // shaders (boxes and meshes).
            let bindings = [vk::DescriptorSetLayoutBinding::default()
                .binding(0)
                .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::VERTEX)];
            let set_layout = device.create_descriptor_set_layout(
                &vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings),
                None,
            )?;
            let layout = device.create_pipeline_layout(
                &vk::PipelineLayoutCreateInfo::default().set_layouts(&[set_layout]),
                None,
            )?;
            // Mesh pipelines: set 0 as above, set 1 = the model's texture,
            // plus the per-draw push constants.
            let tex_bindings = [vk::DescriptorSetLayoutBinding::default()
                .binding(0)
                .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::FRAGMENT)];
            let tex_set_layout = device.create_descriptor_set_layout(
                &vk::DescriptorSetLayoutCreateInfo::default().bindings(&tex_bindings),
                None,
            )?;
            let push_range = [vk::PushConstantRange {
                stage_flags: vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT,
                offset: 0,
                size: std::mem::size_of::<MeshPush>() as u32,
            }];
            let mesh_layout = device.create_pipeline_layout(
                &vk::PipelineLayoutCreateInfo::default()
                    .set_layouts(&[set_layout, tex_set_layout])
                    .push_constant_ranges(&push_range),
                None,
            )?;

            let pipeline = create_pipeline(
                &device,
                render_pass,
                &PipelineDesc {
                    vert: include_bytes!("../shaders/boxes.vert.spv"),
                    frag: include_bytes!("../shaders/boxes.frag.spv"),
                    layout,
                    bindings: &[],
                    attributes: &[],
                    // Boxes are convex, so culling back faces sorts each
                    // box's own faces. With the Y-flipping projection, faces
                    // that are CCW seen from outside are CCW on screen.
                    cull: vk::CullModeFlags::BACK,
                    depth_write: false,
                    depth_op: vk::CompareOp::LESS_OR_EQUAL,
                    color_write: vk::ColorComponentFlags::RGBA,
                },
            )?;
            let vertex_bindings = [vk::VertexInputBindingDescription {
                binding: 0,
                stride: std::mem::size_of::<Vertex>() as u32,
                input_rate: vk::VertexInputRate::VERTEX,
            }];
            let attr = |location, format, offset| vk::VertexInputAttributeDescription {
                location,
                binding: 0,
                format,
                offset,
            };
            let vertex_attributes = [
                attr(0, vk::Format::R32G32B32_SFLOAT, 0),
                attr(1, vk::Format::R32G32B32_SFLOAT, 12),
                attr(2, vk::Format::R32G32_SFLOAT, 24),
            ];
            let mesh_desc = |depth_write, depth_op, color_write| PipelineDesc {
                vert: include_bytes!("../shaders/mesh.vert.spv"),
                frag: include_bytes!("../shaders/mesh.frag.spv"),
                layout: mesh_layout,
                bindings: &vertex_bindings,
                attributes: &vertex_attributes,
                // No culling: the depth prepass already keeps only the
                // nearest surface, and this doesn't depend on which winding
                // a model file uses.
                cull: vk::CullModeFlags::NONE,
                depth_write,
                depth_op,
                color_write,
            };
            let mesh_prepass = create_pipeline(
                &device,
                render_pass,
                &mesh_desc(true, vk::CompareOp::LESS, vk::ColorComponentFlags::empty()),
            )?;
            let mesh_color = create_pipeline(
                &device,
                render_pass,
                &mesh_desc(
                    false,
                    vk::CompareOp::LESS_OR_EQUAL,
                    vk::ColorComponentFlags::RGBA,
                ),
            )?;

            let sampler = device.create_sampler(
                &vk::SamplerCreateInfo::default()
                    .mag_filter(vk::Filter::LINEAR)
                    .min_filter(vk::Filter::LINEAR)
                    .mipmap_mode(vk::SamplerMipmapMode::LINEAR)
                    .address_mode_u(vk::SamplerAddressMode::REPEAT)
                    .address_mode_v(vk::SamplerAddressMode::REPEAT)
                    .address_mode_w(vk::SamplerAddressMode::REPEAT)
                    .max_lod(vk::LOD_CLAMP_NONE),
                None,
            )?;
            let tex_pool = device.create_descriptor_pool(
                &vk::DescriptorPoolCreateInfo::default()
                    .max_sets(MAX_MODELS as u32)
                    .pool_sizes(&[vk::DescriptorPoolSize {
                        ty: vk::DescriptorType::COMBINED_IMAGE_SAMPLER,
                        descriptor_count: MAX_MODELS as u32,
                    }]),
                None,
            )?;

            let pool = device.create_command_pool(
                &vk::CommandPoolCreateInfo::default()
                    .queue_family_index(gpu.queue_family)
                    .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
                None,
            )?;
            let cmds = device.allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default()
                    .command_pool(pool)
                    .command_buffer_count(FRAMES_IN_FLIGHT as u32),
            )?;

            let pool_sizes = [vk::DescriptorPoolSize {
                ty: vk::DescriptorType::STORAGE_BUFFER,
                descriptor_count: FRAMES_IN_FLIGHT as u32,
            }];
            let desc_pool = device.create_descriptor_pool(
                &vk::DescriptorPoolCreateInfo::default()
                    .max_sets(FRAMES_IN_FLIGHT as u32)
                    .pool_sizes(&pool_sizes),
                None,
            )?;
            let layouts = [set_layout; FRAMES_IN_FLIGHT];
            let sets = device.allocate_descriptor_sets(
                &vk::DescriptorSetAllocateInfo::default()
                    .descriptor_pool(desc_pool)
                    .set_layouts(&layouts),
            )?;

            let mut slots = Vec::with_capacity(FRAMES_IN_FLIGHT);
            for (cmd, set) in cmds.into_iter().zip(sets) {
                let (buffer, memory, mapped) = host_buffer(
                    &device,
                    &mem_props,
                    SCENE_BYTES as u64,
                    vk::BufferUsageFlags::STORAGE_BUFFER,
                )?;
                let buffer_info = [vk::DescriptorBufferInfo {
                    buffer,
                    offset: 0,
                    range: vk::WHOLE_SIZE,
                }];
                device.update_descriptor_sets(
                    &[vk::WriteDescriptorSet::default()
                        .dst_set(set)
                        .dst_binding(0)
                        .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                        .buffer_info(&buffer_info)],
                    &[],
                );
                let fence = device.create_fence(
                    &vk::FenceCreateInfo::default().flags(vk::FenceCreateFlags::SIGNALED),
                    None,
                )?;
                slots.push(FrameSlot {
                    cmd,
                    fence,
                    buffer,
                    memory,
                    mapped,
                    set,
                });
            }

            Ok(Self {
                device,
                queue: gpu.queue,
                mem_props,
                format,
                depth_format,
                blit_ok,
                render_pass,
                set_layout,
                desc_pool,
                layout,
                pipeline,
                tex_set_layout,
                tex_pool,
                sampler,
                mesh_layout,
                mesh_prepass,
                mesh_color,
                meshes: vec![],
                pool,
                slots,
                frame: 0,
                clear_color: [0.0; 4],
            })
        }
    }

    /// Records and submits one frame into swapchain image `image_index`, as
    /// seen through the two eyes' `view_proj`: opaque `meshes`, then `boxes`,
    /// then see-through `meshes` (pass both lists back to front; see
    /// [`Renderer`] for why see-through models come last). Beyond
    /// [`MAX_INSTANCES`] boxes, the farthest (first) ones are dropped. The caller must have waited on the
    /// swapchain image.
    pub fn render(
        &mut self,
        target: &Target,
        image_index: u32,
        view_proj: [Mat4; 2],
        meshes: &[MeshDraw],
        boxes: &[BoxInstance],
    ) -> Result<()> {
        let d = &self.device;
        let slot = &self.slots[self.frame];
        // Boxes come back to front, so keeping the tail keeps the nearest.
        let boxes = &boxes[boxes.len().saturating_sub(MAX_INSTANCES)..];
        let count = boxes.len();
        // SAFETY: the fence guarantees the GPU is done with this slot's
        // command buffer and scene buffer before we overwrite them.
        unsafe {
            // The fence is reset only right before the submit that signals it
            // again (below). If recording fails in between, it stays
            // signaled, so nothing ever waits on work that was never submitted.
            d.wait_for_fences(&[slot.fence], true, u64::MAX)?;

            let header = SceneHeader {
                view_proj: [view_proj[0].to_cols_array(), view_proj[1].to_cols_array()],
            };
            std::ptr::copy_nonoverlapping(
                (&header as *const SceneHeader).cast::<u8>(),
                slot.mapped,
                std::mem::size_of::<SceneHeader>(),
            );
            std::ptr::copy_nonoverlapping(
                boxes.as_ptr().cast::<u8>(),
                slot.mapped.add(std::mem::size_of::<SceneHeader>()),
                count * std::mem::size_of::<BoxInstance>(),
            );

            let cmd = slot.cmd;
            d.begin_command_buffer(
                cmd,
                &vk::CommandBufferBeginInfo::default()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            )?;
            let clear = [
                vk::ClearValue {
                    color: vk::ClearColorValue {
                        float32: self.clear_color,
                    },
                },
                vk::ClearValue {
                    depth_stencil: vk::ClearDepthStencilValue {
                        depth: 1.0,
                        stencil: 0,
                    },
                },
            ];
            let area = vk::Rect2D {
                offset: vk::Offset2D::default(),
                extent: target.extent,
            };
            d.cmd_begin_render_pass(
                cmd,
                &vk::RenderPassBeginInfo::default()
                    .render_pass(self.render_pass)
                    .framebuffer(target.images[image_index as usize].1)
                    .render_area(area)
                    .clear_values(&clear),
                vk::SubpassContents::INLINE,
            );
            if count > 0 || !meshes.is_empty() {
                d.cmd_set_viewport(
                    cmd,
                    0,
                    &[vk::Viewport {
                        x: 0.0,
                        y: 0.0,
                        width: target.extent.width as f32,
                        height: target.extent.height as f32,
                        min_depth: 0.0,
                        max_depth: 1.0,
                    }],
                );
                d.cmd_set_scissor(cmd, 0, &[area]);
            }
            // One model: depth prepass, then the color pass.
            let draw_mesh = |draw: &MeshDraw| {
                let Some(m) = self.meshes.get(draw.mesh.0) else {
                    return;
                };
                let push = MeshPush {
                    model: draw.model.to_cols_array(),
                    tint: draw.tint,
                    params: [draw.grey, 0.0, 0.0, 0.0],
                };
                let push_bytes = std::slice::from_raw_parts(
                    (&push as *const MeshPush).cast::<u8>(),
                    std::mem::size_of::<MeshPush>(),
                );
                // Sets and push constants stay bound across the two pipeline
                // binds below, since both use `mesh_layout`.
                d.cmd_bind_descriptor_sets(
                    cmd,
                    vk::PipelineBindPoint::GRAPHICS,
                    self.mesh_layout,
                    0,
                    &[slot.set, m.set],
                    &[],
                );
                d.cmd_bind_vertex_buffers(cmd, 0, &[m.vertex_buffer], &[0]);
                d.cmd_bind_index_buffer(cmd, m.index_buffer, 0, vk::IndexType::UINT32);
                d.cmd_push_constants(
                    cmd,
                    self.mesh_layout,
                    vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT,
                    0,
                    push_bytes,
                );
                for pipeline in [self.mesh_prepass, self.mesh_color] {
                    d.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::GRAPHICS, pipeline);
                    d.cmd_draw_indexed(cmd, m.index_count, 1, 0, 0, 0);
                }
            };
            let opaque = |m: &&MeshDraw| m.tint[3] >= 1.0;
            for draw in meshes.iter().filter(opaque) {
                draw_mesh(draw);
            }
            if count > 0 {
                d.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::GRAPHICS, self.pipeline);
                d.cmd_bind_descriptor_sets(
                    cmd,
                    vk::PipelineBindPoint::GRAPHICS,
                    self.layout,
                    0,
                    &[slot.set],
                    &[],
                );
                // 36 vertices = one box; one instance per box.
                d.cmd_draw(cmd, 36, count as u32, 0, 0);
            }
            // See-through models last, so their depth can't hide the boxes.
            for draw in meshes.iter().filter(|m| !opaque(m)) {
                draw_mesh(draw);
            }
            d.cmd_end_render_pass(cmd);
            d.end_command_buffer(cmd)?;
            d.reset_fences(&[slot.fence])?;
            d.queue_submit(
                self.queue,
                &[vk::SubmitInfo::default().command_buffers(&[cmd])],
                slot.fence,
            )?;
        }
        self.frame = (self.frame + 1) % FRAMES_IN_FLIGHT;
        Ok(())
    }

    /// Uploads a model (geometry + texture). Call before the frame loop: it
    /// waits for the GPU.
    ///
    /// Vertex and index data stay in host-visible memory: a Knuckles model is
    /// ~160 KB, small enough that copying it to device-local memory through a
    /// staging buffer isn't worth the code.
    pub fn upload_model(&mut self, data: &ModelData) -> Result<MeshId> {
        if self.meshes.len() >= MAX_MODELS {
            bail!("more than {MAX_MODELS} models");
        }
        // SAFETY: fresh objects on our device; the texture upload waits for
        // the GPU before returning.
        unsafe {
            let d = &self.device;
            let vbytes = std::mem::size_of_val(data.vertices.as_slice());
            let (vertex_buffer, vertex_memory, ptr) = host_buffer(
                d,
                &self.mem_props,
                vbytes as u64,
                vk::BufferUsageFlags::VERTEX_BUFFER,
            )?;
            std::ptr::copy_nonoverlapping(data.vertices.as_ptr().cast::<u8>(), ptr, vbytes);
            let ibytes = std::mem::size_of_val(data.indices.as_slice());
            let (index_buffer, index_memory, ptr) = host_buffer(
                d,
                &self.mem_props,
                ibytes as u64,
                vk::BufferUsageFlags::INDEX_BUFFER,
            )?;
            std::ptr::copy_nonoverlapping(data.indices.as_ptr().cast::<u8>(), ptr, ibytes);

            let (image, image_memory, view) = self.upload_texture(&data.texture)?;
            let d = &self.device;
            let set = d.allocate_descriptor_sets(
                &vk::DescriptorSetAllocateInfo::default()
                    .descriptor_pool(self.tex_pool)
                    .set_layouts(&[self.tex_set_layout]),
            )?[0];
            let image_info = [vk::DescriptorImageInfo {
                sampler: self.sampler,
                image_view: view,
                image_layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
            }];
            d.update_descriptor_sets(
                &[vk::WriteDescriptorSet::default()
                    .dst_set(set)
                    .dst_binding(0)
                    .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                    .image_info(&image_info)],
                &[],
            );
            self.meshes.push(GpuMesh {
                vertex_buffer,
                vertex_memory,
                index_buffer,
                index_memory,
                index_count: data.indices.len() as u32,
                image,
                image_memory,
                view,
                set,
            });
            Ok(MeshId(self.meshes.len() - 1))
        }
    }

    /// A device-local, mipmapped sRGB texture. Mipmaps matter here: a 2048²
    /// texture on a controller a meter away would shimmer badly without them.
    /// They're generated on the GPU by repeatedly halving with linear blits.
    unsafe fn upload_texture(
        &self,
        tex: &Texture,
    ) -> Result<(vk::Image, vk::DeviceMemory, vk::ImageView)> {
        let d = &self.device;
        let mips = if self.blit_ok {
            32 - tex.width.max(tex.height).leading_zeros()
        } else {
            1
        };
        unsafe {
            let image = d.create_image(
                &vk::ImageCreateInfo::default()
                    .image_type(vk::ImageType::TYPE_2D)
                    .format(TEXTURE_FORMAT)
                    .extent(vk::Extent3D {
                        width: tex.width,
                        height: tex.height,
                        depth: 1,
                    })
                    .mip_levels(mips)
                    .array_layers(1)
                    .samples(vk::SampleCountFlags::TYPE_1)
                    .tiling(vk::ImageTiling::OPTIMAL)
                    .usage(
                        vk::ImageUsageFlags::TRANSFER_DST
                            | vk::ImageUsageFlags::TRANSFER_SRC
                            | vk::ImageUsageFlags::SAMPLED,
                    )
                    .initial_layout(vk::ImageLayout::UNDEFINED),
                None,
            )?;
            let memory = allocate(
                d,
                &self.mem_props,
                d.get_image_memory_requirements(image),
                vk::MemoryPropertyFlags::DEVICE_LOCAL,
            )?;
            d.bind_image_memory(image, memory, 0)?;

            let (staging, staging_memory, ptr) = host_buffer(
                d,
                &self.mem_props,
                tex.rgba.len() as u64,
                vk::BufferUsageFlags::TRANSFER_SRC,
            )?;
            std::ptr::copy_nonoverlapping(tex.rgba.as_ptr(), ptr, tex.rgba.len());

            let cmd = d.allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default()
                    .command_pool(self.pool)
                    .command_buffer_count(1),
            )?[0];
            d.begin_command_buffer(
                cmd,
                &vk::CommandBufferBeginInfo::default()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            )?;
            let barrier = |mip, levels, old, new, src, dst, src_stage, dst_stage| {
                d.cmd_pipeline_barrier(
                    cmd,
                    src_stage,
                    dst_stage,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    &[vk::ImageMemoryBarrier::default()
                        .old_layout(old)
                        .new_layout(new)
                        .src_access_mask(src)
                        .dst_access_mask(dst)
                        .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                        .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                        .image(image)
                        .subresource_range(vk::ImageSubresourceRange {
                            aspect_mask: vk::ImageAspectFlags::COLOR,
                            base_mip_level: mip,
                            level_count: levels,
                            base_array_layer: 0,
                            layer_count: 1,
                        })],
                );
            };
            use vk::AccessFlags as A;
            use vk::ImageLayout as L;
            use vk::PipelineStageFlags as S;
            barrier(
                0,
                mips,
                L::UNDEFINED,
                L::TRANSFER_DST_OPTIMAL,
                A::empty(),
                A::TRANSFER_WRITE,
                S::TOP_OF_PIPE,
                S::TRANSFER,
            );
            let layers = |mip| vk::ImageSubresourceLayers {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                mip_level: mip,
                base_array_layer: 0,
                layer_count: 1,
            };
            d.cmd_copy_buffer_to_image(
                cmd,
                staging,
                image,
                L::TRANSFER_DST_OPTIMAL,
                &[vk::BufferImageCopy {
                    buffer_offset: 0,
                    buffer_row_length: 0,
                    buffer_image_height: 0,
                    image_subresource: layers(0),
                    image_offset: vk::Offset3D::default(),
                    image_extent: vk::Extent3D {
                        width: tex.width,
                        height: tex.height,
                        depth: 1,
                    },
                }],
            );
            let (mut w, mut h) = (tex.width as i32, tex.height as i32);
            for mip in 1..mips {
                barrier(
                    mip - 1,
                    1,
                    L::TRANSFER_DST_OPTIMAL,
                    L::TRANSFER_SRC_OPTIMAL,
                    A::TRANSFER_WRITE,
                    A::TRANSFER_READ,
                    S::TRANSFER,
                    S::TRANSFER,
                );
                let (nw, nh) = ((w / 2).max(1), (h / 2).max(1));
                d.cmd_blit_image(
                    cmd,
                    image,
                    L::TRANSFER_SRC_OPTIMAL,
                    image,
                    L::TRANSFER_DST_OPTIMAL,
                    &[vk::ImageBlit {
                        src_subresource: layers(mip - 1),
                        src_offsets: [vk::Offset3D::default(), vk::Offset3D { x: w, y: h, z: 1 }],
                        dst_subresource: layers(mip),
                        dst_offsets: [vk::Offset3D::default(), vk::Offset3D { x: nw, y: nh, z: 1 }],
                    }],
                    vk::Filter::LINEAR,
                );
                barrier(
                    mip - 1,
                    1,
                    L::TRANSFER_SRC_OPTIMAL,
                    L::SHADER_READ_ONLY_OPTIMAL,
                    A::TRANSFER_READ,
                    A::SHADER_READ,
                    S::TRANSFER,
                    S::FRAGMENT_SHADER,
                );
                (w, h) = (nw, nh);
            }
            barrier(
                mips - 1,
                1,
                L::TRANSFER_DST_OPTIMAL,
                L::SHADER_READ_ONLY_OPTIMAL,
                A::TRANSFER_WRITE,
                A::SHADER_READ,
                S::TRANSFER,
                S::FRAGMENT_SHADER,
            );
            d.end_command_buffer(cmd)?;
            d.queue_submit(
                self.queue,
                &[vk::SubmitInfo::default().command_buffers(&[cmd])],
                vk::Fence::null(),
            )?;
            d.queue_wait_idle(self.queue)?;
            d.free_command_buffers(self.pool, &[cmd]);
            d.destroy_buffer(staging, None);
            d.free_memory(staging_memory, None);

            let view = d.create_image_view(
                &vk::ImageViewCreateInfo::default()
                    .image(image)
                    .view_type(vk::ImageViewType::TYPE_2D)
                    .format(TEXTURE_FORMAT)
                    .subresource_range(vk::ImageSubresourceRange {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        base_mip_level: 0,
                        level_count: mips,
                        base_array_layer: 0,
                        layer_count: 1,
                    }),
                None,
            )?;
            Ok((image, memory, view))
        }
    }

    /// A 2-layer (one per eye) depth image for a render target.
    unsafe fn depth_buffer(
        &self,
        width: u32,
        height: u32,
    ) -> Result<(vk::Image, vk::DeviceMemory, vk::ImageView)> {
        let d = &self.device;
        unsafe {
            let image = d.create_image(
                &vk::ImageCreateInfo::default()
                    .image_type(vk::ImageType::TYPE_2D)
                    .format(self.depth_format)
                    .extent(vk::Extent3D {
                        width,
                        height,
                        depth: 1,
                    })
                    .mip_levels(1)
                    .array_layers(VIEW_COUNT)
                    .samples(vk::SampleCountFlags::TYPE_1)
                    .tiling(vk::ImageTiling::OPTIMAL)
                    .usage(vk::ImageUsageFlags::DEPTH_STENCIL_ATTACHMENT)
                    .initial_layout(vk::ImageLayout::UNDEFINED),
                None,
            )?;
            let memory = allocate(
                d,
                &self.mem_props,
                d.get_image_memory_requirements(image),
                vk::MemoryPropertyFlags::DEVICE_LOCAL,
            )?;
            d.bind_image_memory(image, memory, 0)?;
            let view = d.create_image_view(
                &vk::ImageViewCreateInfo::default()
                    .image(image)
                    .view_type(vk::ImageViewType::TYPE_2D_ARRAY)
                    .format(self.depth_format)
                    .subresource_range(vk::ImageSubresourceRange {
                        aspect_mask: vk::ImageAspectFlags::DEPTH,
                        base_mip_level: 0,
                        level_count: 1,
                        base_array_layer: 0,
                        layer_count: VIEW_COUNT,
                    }),
                None,
            )?;
            Ok((image, memory, view))
        }
    }
}

/// Builds one graphics pipeline for our render pass.
unsafe fn create_pipeline(
    device: &ash::Device,
    render_pass: vk::RenderPass,
    desc: &PipelineDesc,
) -> Result<vk::Pipeline> {
    unsafe {
        let vert = shader(device, desc.vert)?;
        let frag = shader(device, desc.frag)?;
        let stages = [
            vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::VERTEX)
                .module(vert)
                .name(c"main"),
            vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::FRAGMENT)
                .module(frag)
                .name(c"main"),
        ];
        let blend = [vk::PipelineColorBlendAttachmentState {
            // Premultiplied "over": dst = src + dst * (1 - src.a).
            blend_enable: vk::TRUE,
            src_color_blend_factor: vk::BlendFactor::ONE,
            dst_color_blend_factor: vk::BlendFactor::ONE_MINUS_SRC_ALPHA,
            color_blend_op: vk::BlendOp::ADD,
            src_alpha_blend_factor: vk::BlendFactor::ONE,
            dst_alpha_blend_factor: vk::BlendFactor::ONE_MINUS_SRC_ALPHA,
            alpha_blend_op: vk::BlendOp::ADD,
            color_write_mask: desc.color_write,
        }];
        let dynamic = [vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR];
        let result = device.create_graphics_pipelines(
            vk::PipelineCache::null(),
            &[vk::GraphicsPipelineCreateInfo::default()
                .stages(&stages)
                .vertex_input_state(
                    &vk::PipelineVertexInputStateCreateInfo::default()
                        .vertex_binding_descriptions(desc.bindings)
                        .vertex_attribute_descriptions(desc.attributes),
                )
                .input_assembly_state(
                    &vk::PipelineInputAssemblyStateCreateInfo::default()
                        .topology(vk::PrimitiveTopology::TRIANGLE_LIST),
                )
                .viewport_state(
                    &vk::PipelineViewportStateCreateInfo::default()
                        .viewport_count(1)
                        .scissor_count(1),
                )
                .rasterization_state(
                    &vk::PipelineRasterizationStateCreateInfo::default()
                        .polygon_mode(vk::PolygonMode::FILL)
                        .cull_mode(desc.cull)
                        .front_face(vk::FrontFace::COUNTER_CLOCKWISE)
                        .line_width(1.0),
                )
                .multisample_state(
                    &vk::PipelineMultisampleStateCreateInfo::default()
                        .rasterization_samples(vk::SampleCountFlags::TYPE_1),
                )
                .depth_stencil_state(
                    &vk::PipelineDepthStencilStateCreateInfo::default()
                        .depth_test_enable(true)
                        .depth_write_enable(desc.depth_write)
                        .depth_compare_op(desc.depth_op),
                )
                .color_blend_state(
                    &vk::PipelineColorBlendStateCreateInfo::default().attachments(&blend),
                )
                .dynamic_state(
                    &vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dynamic),
                )
                .layout(desc.layout)
                .render_pass(render_pass)
                .subpass(0)],
            None,
        );
        device.destroy_shader_module(vert, None);
        device.destroy_shader_module(frag, None);
        Ok(result.map_err(|(_, e)| e)?[0])
    }
}

/// The first memory type allowed by `type_bits` that has all of `want`.
fn find_memory_type(
    mem_props: &vk::PhysicalDeviceMemoryProperties,
    type_bits: u32,
    want: vk::MemoryPropertyFlags,
) -> Option<u32> {
    (0..mem_props.memory_type_count).find(|&i| {
        type_bits & (1 << i) != 0
            && mem_props.memory_types[i as usize]
                .property_flags
                .contains(want)
    })
}

/// Allocates memory of a type that fits `reqs` and has `want`.
unsafe fn allocate(
    device: &ash::Device,
    mem_props: &vk::PhysicalDeviceMemoryProperties,
    reqs: vk::MemoryRequirements,
    want: vk::MemoryPropertyFlags,
) -> Result<vk::DeviceMemory> {
    let type_index = find_memory_type(mem_props, reqs.memory_type_bits, want)
        .with_context(|| format!("no {want:?} memory type"))?;
    unsafe {
        Ok(device.allocate_memory(
            &vk::MemoryAllocateInfo::default()
                .allocation_size(reqs.size)
                .memory_type_index(type_index),
            None,
        )?)
    }
}

/// A host-visible, host-coherent buffer, persistently mapped. Coherent means
/// CPU writes are visible to the GPU without explicit flushes; the queue
/// submit after writing makes them available.
unsafe fn host_buffer(
    device: &ash::Device,
    mem_props: &vk::PhysicalDeviceMemoryProperties,
    size: u64,
    usage: vk::BufferUsageFlags,
) -> Result<(vk::Buffer, vk::DeviceMemory, *mut u8)> {
    unsafe {
        let buffer = device.create_buffer(
            &vk::BufferCreateInfo::default().size(size).usage(usage),
            None,
        )?;
        let reqs = device.get_buffer_memory_requirements(buffer);
        let want = vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
        let Some(type_index) = find_memory_type(mem_props, reqs.memory_type_bits, want) else {
            device.destroy_buffer(buffer, None);
            bail!("no host-visible memory type for a {size}-byte buffer");
        };
        let memory = device.allocate_memory(
            &vk::MemoryAllocateInfo::default()
                .allocation_size(reqs.size)
                .memory_type_index(type_index),
            None,
        )?;
        device.bind_buffer_memory(buffer, memory, 0)?;
        let mapped = device
            .map_memory(memory, 0, size, vk::MemoryMapFlags::empty())?
            .cast::<u8>();
        Ok((buffer, memory, mapped))
    }
}

impl Renderer {
    /// Debug (`--self-test`): copies swapchain image `image_index`, as just
    /// rendered, back to the CPU. Returns tightly packed RGBA8 rows, eye 0
    /// then eye 1. Slow (waits for the GPU); call it once, between
    /// `render` and releasing the image. The target must be `readable`.
    pub fn read_back(&mut self, target: &Target, image_index: u32) -> Result<Vec<u8>> {
        let d = &self.device;
        let (w, h) = (target.extent.width, target.extent.height);
        let size = (w as u64) * (h as u64) * 4 * VIEW_COUNT as u64;
        let image = target.raw_images[image_index as usize];
        // SAFETY: one-shot buffer + command buffer, waited on before return.
        unsafe {
            d.device_wait_idle()?;
            let buffer = d.create_buffer(
                &vk::BufferCreateInfo::default()
                    .size(size)
                    .usage(vk::BufferUsageFlags::TRANSFER_DST),
                None,
            )?;
            let reqs = d.get_buffer_memory_requirements(buffer);
            let want =
                vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
            let Some(type_index) = find_memory_type(&self.mem_props, reqs.memory_type_bits, want)
            else {
                d.destroy_buffer(buffer, None);
                bail!("no host-visible memory type for the readback buffer");
            };
            let memory = d.allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(reqs.size)
                    .memory_type_index(type_index),
                None,
            )?;
            d.bind_buffer_memory(buffer, memory, 0)?;

            let cmd = d.allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default()
                    .command_pool(self.pool)
                    .command_buffer_count(1),
            )?[0];
            d.begin_command_buffer(
                cmd,
                &vk::CommandBufferBeginInfo::default()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            )?;
            let range = vk::ImageSubresourceRange {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                base_mip_level: 0,
                level_count: 1,
                base_array_layer: 0,
                layer_count: VIEW_COUNT,
            };
            let barrier = |old, new, src, dst| {
                vk::ImageMemoryBarrier::default()
                    .old_layout(old)
                    .new_layout(new)
                    .src_access_mask(src)
                    .dst_access_mask(dst)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .image(image)
                    .subresource_range(range)
            };
            d.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                vk::PipelineStageFlags::TRANSFER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[barrier(
                    vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
                    vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                    vk::AccessFlags::COLOR_ATTACHMENT_WRITE,
                    vk::AccessFlags::TRANSFER_READ,
                )],
            );
            d.cmd_copy_image_to_buffer(
                cmd,
                image,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                buffer,
                &[vk::BufferImageCopy {
                    buffer_offset: 0,
                    buffer_row_length: 0,
                    buffer_image_height: 0,
                    image_subresource: vk::ImageSubresourceLayers {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        mip_level: 0,
                        base_array_layer: 0,
                        layer_count: VIEW_COUNT,
                    },
                    image_offset: vk::Offset3D::default(),
                    image_extent: vk::Extent3D {
                        width: w,
                        height: h,
                        depth: 1,
                    },
                }],
            );
            // Back to the layout OpenXR expects at release.
            d.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[barrier(
                    vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                    vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
                    vk::AccessFlags::TRANSFER_READ,
                    vk::AccessFlags::COLOR_ATTACHMENT_WRITE,
                )],
            );
            d.end_command_buffer(cmd)?;
            d.queue_submit(
                self.queue,
                &[vk::SubmitInfo::default().command_buffers(&[cmd])],
                vk::Fence::null(),
            )?;
            d.queue_wait_idle(self.queue)?;

            let ptr = d.map_memory(memory, 0, size, vk::MemoryMapFlags::empty())?;
            let pixels = std::slice::from_raw_parts(ptr.cast::<u8>(), size as usize).to_vec();
            d.unmap_memory(memory);
            d.free_command_buffers(self.pool, &[cmd]);
            d.destroy_buffer(buffer, None);
            d.free_memory(memory, None);
            Ok(pixels)
        }
    }
}

impl Drop for Renderer {
    fn drop(&mut self) {
        // SAFETY: wait for in-flight frames, then destroy in reverse order.
        unsafe {
            // Wait for submitted work only. Waiting on the frame fences
            // instead could hang forever on a fence whose submit failed.
            let _ = self.device.device_wait_idle();
            for m in self.meshes.drain(..) {
                self.device.destroy_buffer(m.vertex_buffer, None);
                self.device.free_memory(m.vertex_memory, None);
                self.device.destroy_buffer(m.index_buffer, None);
                self.device.free_memory(m.index_memory, None);
                self.device.destroy_image_view(m.view, None);
                self.device.destroy_image(m.image, None);
                self.device.free_memory(m.image_memory, None);
            }
            self.device.destroy_descriptor_pool(self.tex_pool, None);
            self.device.destroy_sampler(self.sampler, None);
            self.device.destroy_pipeline(self.mesh_prepass, None);
            self.device.destroy_pipeline(self.mesh_color, None);
            self.device.destroy_pipeline_layout(self.mesh_layout, None);
            self.device
                .destroy_descriptor_set_layout(self.tex_set_layout, None);
            for slot in self.slots.drain(..) {
                self.device.destroy_fence(slot.fence, None);
                self.device.destroy_buffer(slot.buffer, None);
                self.device.free_memory(slot.memory, None); // also unmaps
            }
            self.device.destroy_descriptor_pool(self.desc_pool, None);
            self.device
                .destroy_descriptor_set_layout(self.set_layout, None);
            self.device.destroy_command_pool(self.pool, None);
            self.device.destroy_pipeline(self.pipeline, None);
            self.device.destroy_pipeline_layout(self.layout, None);
            self.device.destroy_render_pass(self.render_pass, None);
        }
    }
}

fn shader(device: &ash::Device, spv: &[u8]) -> Result<vk::ShaderModule> {
    let code = ash::util::read_spv(&mut Cursor::new(spv))?;
    // SAFETY: valid SPIR-V produced by glslc (see shaders/compile.sh).
    Ok(unsafe {
        device.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&code), None)?
    })
}
