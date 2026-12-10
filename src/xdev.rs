//! Hand-written bindings for Monado's XR_MNDX_xdev_space extension.
//!
//! Why hand-written: XR_MNDX_xdev_space is not in the Khronos registry
//! (xr.xml), so `openxr-sys` (generated from xr.xml) has no types for it. The
//! layouts below are transcribed from Monado's preview header:
//!
//!   monado/src/external/openxr_includes/openxr/XR_MNDX_xdev_space.h
//!   (spec version 3, extension number 445 -> struct type base 1000444000)
//!
//! What the extension gives us: Monado's internal device list (`xrt_device`s,
//! "xdevs"), each with a name and serial, plus the ability to create an XrSpace
//! that follows a device's main pose. No action sets, no interaction profiles,
//! no bindings, so it works for trackers that have no input profile at all.
//!
//! Things worth knowing, verified in Monado's oxr_xdev.c (main, Dec 2026):
//! * The list is a snapshot of `xsysd->static_xdevs`. Monado has no device
//!   hotplug yet, so `generation_number` is always 1. A device that Monado
//!   didn't create at startup will never appear.
//! * `canCreateSpace` is true only if the device has a pose input Monado
//!   recognises (head pose, generic tracker pose, or one of a list of
//!   controller grip poses). Otherwise you can list it but not locate it.

use std::ffi::{c_char, c_void, CStr};
use std::ptr;

use anyhow::{bail, Result};
use openxr as xr;
use xr::sys;

/// NUL-terminated, matching how `openxr::ExtensionSet::other` stores names.
pub const EXTENSION_NAME: &[u8] = b"XR_MNDX_xdev_space\0";

// XR_STRUCT_ENUM values from the header.
const TYPE_SYSTEM_XDEV_SPACE_PROPERTIES_MNDX: i32 = 1000444001;
const TYPE_CREATE_XDEV_LIST_INFO_MNDX: i32 = 1000444002;
const TYPE_GET_XDEV_INFO_MNDX: i32 = 1000444003;
const TYPE_XDEV_PROPERTIES_MNDX: i32 = 1000444004;
const TYPE_CREATE_XDEV_SPACE_INFO_MNDX: i32 = 1000444005;

/// `XR_DEFINE_ATOM(XrXDevIdMNDX)`: a plain uint64_t.
pub type XDevId = u64;

/// `XR_DEFINE_HANDLE(XrXDevListMNDX)`: a pointer-sized opaque handle. On 64-bit
/// Linux that is ABI-identical to a u64, which is also how openxr-sys
/// represents every other handle.
#[repr(transparent)]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct XDevListHandle(pub u64);

#[repr(C)]
struct SystemXDevSpacePropertiesMNDX {
    ty: sys::StructureType,
    next: *mut c_void,
    supports_xdev_space: sys::Bool32,
}

#[repr(C)]
struct CreateXDevListInfoMNDX {
    ty: sys::StructureType,
    next: *const c_void,
}

#[repr(C)]
struct GetXDevInfoMNDX {
    ty: sys::StructureType,
    next: *const c_void,
    id: XDevId,
}

#[repr(C)]
struct XDevPropertiesMNDX {
    ty: sys::StructureType,
    next: *mut c_void,
    name: [c_char; 256],
    serial: [c_char; 256],
    can_create_space: sys::Bool32,
}

#[repr(C)]
struct CreateXDevSpaceInfoMNDX {
    ty: sys::StructureType,
    next: *const c_void,
    xdev_list: XDevListHandle,
    id: XDevId,
    offset: sys::Posef,
}

// These structs are written by hand from Monado's header, so check the C
// layout at compile time: a wrong field order or type would fail the build
// here instead of corrupting memory at run time.
#[cfg(target_pointer_width = "64")]
const _: () = {
    use std::mem::{offset_of, size_of};
    assert!(size_of::<GetXDevInfoMNDX>() == 24);
    assert!(size_of::<XDevPropertiesMNDX>() == 536);
    assert!(offset_of!(XDevPropertiesMNDX, name) == 16);
    assert!(offset_of!(XDevPropertiesMNDX, serial) == 272);
    assert!(offset_of!(XDevPropertiesMNDX, can_create_space) == 528);
    assert!(size_of::<CreateXDevSpaceInfoMNDX>() == 64);
    assert!(offset_of!(CreateXDevSpaceInfoMNDX, offset) == 32);
};

type PfnCreateXDevList = unsafe extern "system" fn(
    sys::Session,
    *const CreateXDevListInfoMNDX,
    *mut XDevListHandle,
) -> sys::Result;
type PfnGetXDevListGenerationNumber =
    unsafe extern "system" fn(XDevListHandle, *mut u64) -> sys::Result;
type PfnEnumerateXDevs =
    unsafe extern "system" fn(XDevListHandle, u32, *mut u32, *mut XDevId) -> sys::Result;
type PfnGetXDevProperties = unsafe extern "system" fn(
    XDevListHandle,
    *const GetXDevInfoMNDX,
    *mut XDevPropertiesMNDX,
) -> sys::Result;
type PfnDestroyXDevList = unsafe extern "system" fn(XDevListHandle) -> sys::Result;
type PfnCreateXDevSpace = unsafe extern "system" fn(
    sys::Session,
    *const CreateXDevSpaceInfoMNDX,
    *mut sys::Space,
) -> sys::Result;

fn check(r: sys::Result, what: &str) -> Result<()> {
    if r.into_raw() < 0 {
        bail!("{what} failed: {r:?}");
    }
    Ok(())
}

/// Function pointers for the extension, fetched via xrGetInstanceProcAddr.
#[derive(Copy, Clone)]
pub struct XDevFns {
    create_list: PfnCreateXDevList,
    get_generation: PfnGetXDevListGenerationNumber,
    enumerate: PfnEnumerateXDevs,
    get_properties: PfnGetXDevProperties,
    destroy_list: PfnDestroyXDevList,
    create_space: PfnCreateXDevSpace,
}

impl XDevFns {
    /// The instance must have been created with [`EXTENSION_NAME`] enabled.
    pub fn load(instance: &xr::Instance) -> Result<Self> {
        let gipa = instance.entry().fp().get_instance_proc_addr;
        let get = |name: &CStr| -> Result<sys::pfn::VoidFunction> {
            let mut f: Option<sys::pfn::VoidFunction> = None;
            // SAFETY: valid instance handle and NUL-terminated name.
            let r = unsafe { gipa(instance.as_raw(), name.as_ptr(), &mut f) };
            check(r, &format!("xrGetInstanceProcAddr({name:?})"))?;
            match f {
                Some(f) => Ok(f),
                None => bail!("runtime returned NULL for {name:?}"),
            }
        };
        // SAFETY: each pointer is cast to the signature declared in the header.
        unsafe {
            use std::mem::transmute;
            use sys::pfn::VoidFunction as V;
            Ok(Self {
                create_list: transmute::<V, PfnCreateXDevList>(get(c"xrCreateXDevListMNDX")?),
                get_generation: transmute::<V, PfnGetXDevListGenerationNumber>(get(
                    c"xrGetXDevListGenerationNumberMNDX",
                )?),
                enumerate: transmute::<V, PfnEnumerateXDevs>(get(c"xrEnumerateXDevsMNDX")?),
                get_properties: transmute::<V, PfnGetXDevProperties>(get(
                    c"xrGetXDevPropertiesMNDX",
                )?),
                destroy_list: transmute::<V, PfnDestroyXDevList>(get(c"xrDestroyXDevListMNDX")?),
                create_space: transmute::<V, PfnCreateXDevSpace>(get(c"xrCreateXDevSpaceMNDX")?),
            })
        }
    }
}

/// Asks the runtime whether this system supports xdev spaces, by chaining
/// XrSystemXDevSpacePropertiesMNDX onto xrGetSystemProperties.
pub fn system_supports_xdev_space(instance: &xr::Instance, system: xr::SystemId) -> Result<bool> {
    let mut ext = SystemXDevSpacePropertiesMNDX {
        ty: sys::StructureType::from_raw(TYPE_SYSTEM_XDEV_SPACE_PROPERTIES_MNDX),
        next: ptr::null_mut(),
        supports_xdev_space: sys::FALSE,
    };
    // SAFETY: SystemProperties is plain old data; all-zero is a valid value.
    let mut props: sys::SystemProperties = unsafe { std::mem::zeroed() };
    props.ty = sys::SystemProperties::TYPE;
    props.next = (&mut ext as *mut SystemXDevSpacePropertiesMNDX).cast();
    // SAFETY: valid handles, correctly chained output structs.
    let r = unsafe { (instance.fp().get_system_properties)(instance.as_raw(), system, &mut props) };
    check(r, "xrGetSystemProperties")?;
    Ok(ext.supports_xdev_space.into())
}

#[derive(Clone, Debug)]
pub struct XDevInfo {
    pub id: XDevId,
    pub name: String,
    pub serial: String,
    pub can_create_space: bool,
}

/// Owned XrXDevListMNDX. Destroyed on drop. Spaces created from it are
/// children of the *session*, not of the list, but keep the list alive while
/// you use its ids anyway: ids are only meaningful relative to their list.
pub struct XDevList {
    fns: XDevFns,
    handle: XDevListHandle,
}

impl XDevList {
    pub fn new(fns: XDevFns, session: sys::Session) -> Result<Self> {
        let info = CreateXDevListInfoMNDX {
            ty: sys::StructureType::from_raw(TYPE_CREATE_XDEV_LIST_INFO_MNDX),
            next: ptr::null(),
        };
        let mut handle = XDevListHandle(0);
        // SAFETY: valid session, info, and out pointer.
        check(
            unsafe { (fns.create_list)(session, &info, &mut handle) },
            "xrCreateXDevListMNDX",
        )?;
        Ok(Self { fns, handle })
    }

    /// Changes whenever the runtime's device set changes. A new list must be
    /// created to see the new set. (Monado currently always returns 1.)
    pub fn generation(&self) -> Result<u64> {
        let mut g = 0u64;
        // SAFETY: valid handle and out pointer.
        check(
            unsafe { (self.fns.get_generation)(self.handle, &mut g) },
            "xrGetXDevListGenerationNumberMNDX",
        )?;
        Ok(g)
    }

    /// Standard OpenXR two-call idiom: ask for the count, then fill.
    pub fn ids(&self) -> Result<Vec<XDevId>> {
        let mut count = 0u32;
        // SAFETY: capacity 0 with null array is the documented count query.
        check(
            unsafe { (self.fns.enumerate)(self.handle, 0, &mut count, ptr::null_mut()) },
            "xrEnumerateXDevsMNDX(count)",
        )?;
        let mut ids = vec![0 as XDevId; count as usize];
        // SAFETY: `ids` has room for `count` elements.
        check(
            unsafe { (self.fns.enumerate)(self.handle, count, &mut count, ids.as_mut_ptr()) },
            "xrEnumerateXDevsMNDX",
        )?;
        ids.truncate(count as usize);
        Ok(ids)
    }

    pub fn info(&self, id: XDevId) -> Result<XDevInfo> {
        let get = GetXDevInfoMNDX {
            ty: sys::StructureType::from_raw(TYPE_GET_XDEV_INFO_MNDX),
            next: ptr::null(),
            id,
        };
        let mut props = XDevPropertiesMNDX {
            ty: sys::StructureType::from_raw(TYPE_XDEV_PROPERTIES_MNDX),
            next: ptr::null_mut(),
            name: [0; 256],
            serial: [0; 256],
            can_create_space: sys::FALSE,
        };
        // SAFETY: valid handle and structs.
        check(
            unsafe { (self.fns.get_properties)(self.handle, &get, &mut props) },
            "xrGetXDevPropertiesMNDX",
        )?;
        Ok(XDevInfo {
            id,
            name: c_buf_to_string(&props.name),
            serial: c_buf_to_string(&props.serial),
            can_create_space: props.can_create_space.into(),
        })
    }

    /// Returns a raw XrSpace that tracks the device's main pose. Wrap it in
    /// `openxr::Space::reference_from_raw` so it is destroyed on drop.
    pub fn create_space(&self, session: sys::Session, id: XDevId) -> Result<sys::Space> {
        let info = CreateXDevSpaceInfoMNDX {
            ty: sys::StructureType::from_raw(TYPE_CREATE_XDEV_SPACE_INFO_MNDX),
            next: ptr::null(),
            xdev_list: self.handle,
            id,
            offset: sys::Posef::IDENTITY,
        };
        let mut space = <sys::Space as sys::Handle>::NULL;
        // SAFETY: valid session, info, and out pointer.
        check(
            unsafe { (self.fns.create_space)(session, &info, &mut space) },
            "xrCreateXDevSpaceMNDX",
        )?;
        Ok(space)
    }
}

impl Drop for XDevList {
    fn drop(&mut self) {
        // SAFETY: handle came from xrCreateXDevListMNDX and is destroyed once.
        unsafe { (self.fns.destroy_list)(self.handle) };
    }
}

fn c_buf_to_string(buf: &[c_char]) -> String {
    let bytes: Vec<u8> = buf
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| c as u8)
        .collect();
    String::from_utf8_lossy(&bytes).into_owned()
}
