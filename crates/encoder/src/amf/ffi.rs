//! Minimal FFI for the AMD Advanced Media Framework (AMF) runtime.
//!
//! Transcribed from the C interface of the MIT-licensed AMF SDK headers
//! (<https://github.com/GPUOpen-LibrariesAndSDKs/AMF>, `amf/public/include`,
//! commit 57ee0cfb, SDK version 1.5.3). Only the methods we call are typed;
//! the others are `usize` placeholders that keep the vtable offsets correct.
//! The order of every vtable below matches the `*Vtbl` structs in those
//! headers exactly (Windows branch of `#if defined(_WIN32)` where relevant).
//!
//! All AMF methods use `AMF_STD_CALL` (= the platform ABI on x64), and the
//! entry points `AMFInit` / `AMFQueryVersion` use `AMF_CDECL_CALL`.

#![allow(non_snake_case, non_camel_case_types, dead_code)]

use std::ffi::c_void;

pub type AMF_RESULT = i32;
pub const AMF_OK: AMF_RESULT = 0;
pub const AMF_FAIL: AMF_RESULT = 1;
pub const AMF_EOF: AMF_RESULT = 23;
pub const AMF_REPEAT: AMF_RESULT = 24;
pub const AMF_INPUT_FULL: AMF_RESULT = 25;
pub const AMF_NEED_MORE_INPUT: AMF_RESULT = 44;

/// Names for AMF_RESULT values, index = value (Result.h order).
pub const AMF_RESULT_NAMES: &[&str] = &[
    "AMF_OK", "AMF_FAIL", "AMF_UNEXPECTED", "AMF_ACCESS_DENIED", "AMF_INVALID_ARG",
    "AMF_OUT_OF_RANGE", "AMF_OUT_OF_MEMORY", "AMF_INVALID_POINTER", "AMF_NO_INTERFACE",
    "AMF_NOT_IMPLEMENTED", "AMF_NOT_SUPPORTED", "AMF_NOT_FOUND", "AMF_ALREADY_INITIALIZED",
    "AMF_NOT_INITIALIZED", "AMF_INVALID_FORMAT", "AMF_WRONG_STATE", "AMF_FILE_NOT_OPEN",
    "AMF_NO_DEVICE", "AMF_DIRECTX_FAILED", "AMF_OPENCL_FAILED", "AMF_GLX_FAILED",
    "AMF_XV_FAILED", "AMF_ALSA_FAILED", "AMF_EOF", "AMF_REPEAT", "AMF_INPUT_FULL",
    "AMF_RESOLUTION_CHANGED", "AMF_RESOLUTION_UPDATED", "AMF_INVALID_DATA_TYPE",
    "AMF_INVALID_RESOLUTION", "AMF_CODEC_NOT_SUPPORTED", "AMF_SURFACE_FORMAT_NOT_SUPPORTED",
    "AMF_SURFACE_MUST_BE_SHARED", "AMF_DECODER_NOT_PRESENT",
    "AMF_DECODER_SURFACE_ALLOCATION_FAILED", "AMF_DECODER_NO_FREE_SURFACES",
    "AMF_ENCODER_NOT_PRESENT", "AMF_DEM_ERROR", "AMF_DEM_PROPERTY_READONLY",
    "AMF_DEM_REMOTE_DISPLAY_CREATE_FAILED", "AMF_DEM_START_ENCODING_FAILED",
    "AMF_DEM_QUERY_OUTPUT_FAILED", "AMF_TAN_CLIPPING_WAS_REQUIRED",
    "AMF_TAN_UNSUPPORTED_VERSION", "AMF_NEED_MORE_INPUT", "AMF_VULKAN_FAILED",
];

pub fn result_name(r: AMF_RESULT) -> &'static str {
    AMF_RESULT_NAMES.get(r as usize).copied().unwrap_or("AMF_<unknown>")
}

/// AMF_MAKE_FULL_VERSION(1, 5, 3, 0) — the header version we transcribed.
pub const AMF_FULL_VERSION: u64 = (1u64 << 48) | (5u64 << 32) | (3u64 << 16);

pub const AMF_MEMORY_DX11: i32 = 3;
pub const AMF_DX11_0: i32 = 110;
pub const AMF_DX11_1: i32 = 111;

pub const AMF_SURFACE_NV12: i32 = 1;
pub const AMF_SURFACE_BGRA: i32 = 3;

// AMF_VARIANT_TYPE
pub const AMF_VARIANT_BOOL: i32 = 1;
pub const AMF_VARIANT_INT64: i32 = 2;
pub const AMF_VARIANT_SIZE: i32 = 5;
pub const AMF_VARIANT_RATE: i32 = 7;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct AMFSize {
    pub width: i32,
    pub height: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct AMFRate {
    pub num: u32,
    pub den: u32,
}

/// Union part of `AMFVariantStruct`. Largest members (AMFRect,
/// AMFFloatVector4D) are 16 bytes; alignment 8 (int64/double/pointers).
#[repr(C)]
#[derive(Clone, Copy)]
pub union AMFVariantValue {
    pub bool_value: u8,
    pub int64_value: i64,
    pub double_value: f64,
    pub ptr_value: *mut c_void,
    pub size_value: AMFSize,
    pub rate_value: AMFRate,
    pub _rect: [i32; 4],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct AMFVariantStruct {
    pub type_: i32,
    pub value: AMFVariantValue,
}

impl AMFVariantStruct {
    pub fn empty() -> Self {
        Self { type_: 0, value: AMFVariantValue { _rect: [0; 4] } }
    }
    pub fn int64(v: i64) -> Self {
        let mut s = Self::empty();
        s.type_ = AMF_VARIANT_INT64;
        s.value.int64_value = v;
        s
    }
    pub fn bool(v: bool) -> Self {
        let mut s = Self::empty();
        s.type_ = AMF_VARIANT_BOOL;
        s.value.bool_value = v as u8;
        s
    }
    pub fn size(width: i32, height: i32) -> Self {
        let mut s = Self::empty();
        s.type_ = AMF_VARIANT_SIZE;
        s.value.size_value = AMFSize { width, height };
        s
    }
    pub fn rate(num: u32, den: u32) -> Self {
        let mut s = Self::empty();
        s.type_ = AMF_VARIANT_RATE;
        s.value.rate_value = AMFRate { num, den };
        s
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct AMFGuid {
    pub data1: u32,
    pub data2: u16,
    pub data3: u16,
    pub data4: [u8; 8],
}

/// IID of AMFBuffer (Buffer.h).
pub const IID_AMF_BUFFER: AMFGuid = AMFGuid {
    data1: 0xb04b7248,
    data2: 0xb6f0,
    data3: 0x4321,
    data4: [0xb6, 0x91, 0xba, 0xa4, 0x74, 0x0f, 0x9f, 0xcb],
};

pub type AMFInit_Fn = unsafe extern "C" fn(version: u64, factory: *mut *mut AMFFactory) -> AMF_RESULT;
pub type AMFQueryVersion_Fn = unsafe extern "C" fn(version: *mut u64) -> AMF_RESULT;

// ---- common prefixes -------------------------------------------------------

/// AMFInterface + AMFPropertyStorage methods (13 entries), shared prefix of
/// every vtable below except AMFFactory.
#[repr(C)]
pub struct PropertyStorageVtbl<T> {
    pub Acquire: unsafe extern "system" fn(*mut T) -> i32,
    pub Release: unsafe extern "system" fn(*mut T) -> i32,
    pub QueryInterface: unsafe extern "system" fn(*mut T, *const AMFGuid, *mut *mut c_void) -> AMF_RESULT,
    pub SetProperty: unsafe extern "system" fn(*mut T, *const u16, AMFVariantStruct) -> AMF_RESULT,
    pub GetProperty: unsafe extern "system" fn(*mut T, *const u16, *mut AMFVariantStruct) -> AMF_RESULT,
    pub HasProperty: usize,
    pub GetPropertyCount: usize,
    pub GetPropertyAt: usize,
    pub Clear: usize,
    pub AddTo: usize,
    pub CopyTo: usize,
    pub AddObserver: usize,
    pub RemoveObserver: usize,
}

/// AMFData methods (10 entries) following the property-storage prefix.
#[repr(C)]
pub struct DataVtblPart<T> {
    pub GetMemoryType: usize,
    pub Duplicate: usize,
    pub Convert: usize,
    pub Interop: usize,
    pub GetDataType: usize,
    pub IsReusable: usize,
    pub SetPts: unsafe extern "system" fn(*mut T, i64),
    pub GetPts: unsafe extern "system" fn(*mut T) -> i64,
    pub SetDuration: unsafe extern "system" fn(*mut T, i64),
    pub GetDuration: usize,
}

// ---- AMFFactory (not an AMFInterface) -------------------------------------

#[repr(C)]
pub struct AMFFactoryVtbl {
    pub CreateContext: unsafe extern "system" fn(*mut AMFFactory, *mut *mut AMFContext) -> AMF_RESULT,
    pub CreateComponent: unsafe extern "system" fn(
        *mut AMFFactory,
        *mut AMFContext,
        *const u16,
        *mut *mut AMFComponent,
    ) -> AMF_RESULT,
    pub SetCacheFolder: usize,
    pub GetCacheFolder: usize,
    pub GetDebug: usize,
    pub GetTrace: usize,
    pub GetPrograms: usize,
}
#[repr(C)]
pub struct AMFFactory {
    pub vtbl: *const AMFFactoryVtbl,
}

// ---- AMFContext ------------------------------------------------------------

#[repr(C)]
pub struct AMFContextVtbl {
    pub base: PropertyStorageVtbl<AMFContext>,
    pub Terminate: unsafe extern "system" fn(*mut AMFContext) -> AMF_RESULT,
    // DX9
    pub InitDX9: usize,
    pub GetDX9Device: usize,
    pub LockDX9: usize,
    pub UnlockDX9: usize,
    // DX11
    pub InitDX11: unsafe extern "system" fn(*mut AMFContext, *mut c_void, i32) -> AMF_RESULT,
    pub GetDX11Device: usize,
    pub LockDX11: usize,
    pub UnlockDX11: usize,
    // OpenCL (8)
    pub _opencl: [usize; 8],
    // OpenGL (5)
    pub _opengl: [usize; 5],
    // XV (4)
    pub _xv: [usize; 4],
    // Gralloc (4)
    pub _gralloc: [usize; 4],
    // Allocation
    pub AllocBuffer: usize,
    pub AllocSurface: usize,
    pub AllocAudioBuffer: usize,
    // Wrap existing objects
    pub CreateBufferFromHostNative: usize,
    pub CreateSurfaceFromHostNative: usize,
    pub CreateSurfaceFromDX9Native: usize,
    pub CreateSurfaceFromDX11Native: unsafe extern "system" fn(
        *mut AMFContext,
        *mut c_void,
        *mut *mut AMFSurface,
        *mut c_void,
    ) -> AMF_RESULT,
    pub CreateSurfaceFromOpenGLNative: usize,
    pub CreateSurfaceFromGrallocNative: usize,
    pub CreateSurfaceFromOpenCLNative: usize,
    pub CreateBufferFromOpenCLNative: usize,
    pub GetCompute: usize,
}
#[repr(C)]
pub struct AMFContext {
    pub vtbl: *const AMFContextVtbl,
}

// ---- AMFComponent ----------------------------------------------------------

#[repr(C)]
pub struct AMFComponentVtbl {
    pub base: PropertyStorageVtbl<AMFComponent>,
    // AMFPropertyStorageEx (Windows order)
    pub GetPropertiesInfoCount: usize,
    pub GetPropertyInfo: usize,
    pub GetPropertyInfoAt: usize,
    pub ValidateProperty: usize,
    // AMFComponent
    pub Init: unsafe extern "system" fn(*mut AMFComponent, i32, i32, i32) -> AMF_RESULT,
    pub ReInit: usize,
    pub Terminate: unsafe extern "system" fn(*mut AMFComponent) -> AMF_RESULT,
    pub Drain: unsafe extern "system" fn(*mut AMFComponent) -> AMF_RESULT,
    pub Flush: unsafe extern "system" fn(*mut AMFComponent) -> AMF_RESULT,
    pub SubmitInput: unsafe extern "system" fn(*mut AMFComponent, *mut AMFData) -> AMF_RESULT,
    pub QueryOutput: unsafe extern "system" fn(*mut AMFComponent, *mut *mut AMFData) -> AMF_RESULT,
    pub GetContext: usize,
    pub SetOutputDataAllocatorCB: usize,
    pub GetCaps: usize,
    pub Optimize: usize,
}
#[repr(C)]
pub struct AMFComponent {
    pub vtbl: *const AMFComponentVtbl,
}

// ---- AMFData / AMFSurface / AMFBuffer --------------------------------------

#[repr(C)]
pub struct AMFDataVtbl {
    pub base: PropertyStorageVtbl<AMFData>,
    pub data: DataVtblPart<AMFData>,
}
#[repr(C)]
pub struct AMFData {
    pub vtbl: *const AMFDataVtbl,
}

#[repr(C)]
pub struct AMFSurfaceVtbl {
    pub base: PropertyStorageVtbl<AMFSurface>,
    pub data: DataVtblPart<AMFSurface>,
    pub GetFormat: usize,
    pub GetPlanesCount: usize,
    pub GetPlaneAt: usize,
    pub GetPlane: usize,
    pub GetFrameType: usize,
    pub SetFrameType: usize,
    pub SetCrop: usize,
    pub CopySurfaceRegion: usize,
    pub AddObserver_Surface: usize,
    pub RemoveObserver_Surface: usize,
}
#[repr(C)]
pub struct AMFSurface {
    pub vtbl: *const AMFSurfaceVtbl,
}

#[repr(C)]
pub struct AMFBufferVtbl {
    pub base: PropertyStorageVtbl<AMFBuffer>,
    pub data: DataVtblPart<AMFBuffer>,
    pub SetSize: usize,
    pub GetSize: unsafe extern "system" fn(*mut AMFBuffer) -> usize,
    pub GetNative: unsafe extern "system" fn(*mut AMFBuffer) -> *mut c_void,
    pub AddObserver_Buffer: usize,
    pub RemoveObserver_Buffer: usize,
}
#[repr(C)]
pub struct AMFBuffer {
    pub vtbl: *const AMFBufferVtbl,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn variant_layout_matches_c() {
        // enum (4) + padding (4) + 16-byte union aligned to 8.
        assert_eq!(size_of::<AMFVariantStruct>(), 24);
        assert_eq!(std::mem::align_of::<AMFVariantStruct>(), 8);
    }

    #[test]
    fn vtable_offsets() {
        let p = size_of::<usize>();
        assert_eq!(size_of::<PropertyStorageVtbl<AMFContext>>(), 13 * p);
        // Terminate is entry 13; InitDX11 is entry 18.
        assert_eq!(std::mem::offset_of!(AMFContextVtbl, InitDX11), 18 * p);
        // 13 + Terminate + 4 DX9 + 4 DX11 + 8 + 5 + 4 + 4 + 3 alloc + 3 wrap = 49.
        assert_eq!(std::mem::offset_of!(AMFContextVtbl, CreateSurfaceFromDX11Native), 49 * p);
        // 13 + 4 PropertyStorageEx → Init at 17, SubmitInput at 22, QueryOutput 23.
        assert_eq!(std::mem::offset_of!(AMFComponentVtbl, Init), 17 * p);
        assert_eq!(std::mem::offset_of!(AMFComponentVtbl, SubmitInput), 22 * p);
        assert_eq!(std::mem::offset_of!(AMFComponentVtbl, QueryOutput), 23 * p);
        // 13 + 10 data → SetSize 23, GetSize 24, GetNative 25.
        assert_eq!(std::mem::offset_of!(AMFBufferVtbl, GetNative), 25 * p);
        assert_eq!(std::mem::offset_of!(AMFSurfaceVtbl, data) + 6 * p, 19 * p); // SetPts
    }

    #[test]
    fn result_names_cover_header() {
        assert_eq!(result_name(AMF_EOF), "AMF_EOF");
        assert_eq!(result_name(AMF_REPEAT), "AMF_REPEAT");
        assert_eq!(result_name(AMF_INPUT_FULL), "AMF_INPUT_FULL");
        assert_eq!(result_name(AMF_NEED_MORE_INPUT), "AMF_NEED_MORE_INPUT");
    }
}
