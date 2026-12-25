//! Lets the NVIDIA encoder read memory that Vulkan wrote.
//!
//! FFmpeg owns the CUDA context. The calls it does not wrap come from the
//! driver's library.

use std::ffi::{CStr, c_char, c_int, c_uint, c_ulonglong, c_void};
use std::os::fd::{IntoRawFd, OwnedFd};
use std::ptr;
use std::sync::{Arc, OnceLock};

use anyhow::{Context, Result, anyhow, bail, ensure};
use ffmpeg_sys_next as ff;

use super::ffi::{Frame, check};

type CuResult = c_int;
type CuContext = *mut c_void;
type CuExternalMemory = *mut c_void;
type CuDevicePointer = c_ulonglong;

const OPAQUE_FD: c_int = 1;
const DEDICATED: c_uint = 1;

#[repr(C)]
struct HandleDescription {
    kind: c_int,
    /// A union whose largest member is two pointers.
    handle: [u64; 2],
    size: c_ulonglong,
    flags: c_uint,
    reserved: [c_uint; 16],
}

#[repr(C)]
struct BufferDescription {
    offset: c_ulonglong,
    size: c_ulonglong,
    flags: c_uint,
    reserved: [c_uint; 16],
}

/// The driver's library, loaded once and never unloaded: FFmpeg drops its own
/// reference after every recording.
struct Library {
    init: unsafe extern "C" fn(c_uint) -> CuResult,
    push: unsafe extern "C" fn(CuContext) -> CuResult,
    pop: unsafe extern "C" fn(*mut CuContext) -> CuResult,
    device: unsafe extern "C" fn(*mut c_int) -> CuResult,
    uuid: unsafe extern "C" fn(*mut [u8; 16], c_int) -> CuResult,
    import: unsafe extern "C" fn(*mut CuExternalMemory, *const HandleDescription) -> CuResult,
    map: unsafe extern "C" fn(
        *mut CuDevicePointer,
        CuExternalMemory,
        *const BufferDescription,
    ) -> CuResult,
    free: unsafe extern "C" fn(CuDevicePointer) -> CuResult,
    destroy: unsafe extern "C" fn(CuExternalMemory) -> CuResult,
}

static LIBRARY: OnceLock<Result<Library, String>> = OnceLock::new();

/// Loads and starts CUDA if that was not tried yet.
pub(super) fn prepare() -> Result<()> {
    library().map(drop)
}

fn library() -> Result<&'static Library> {
    LIBRARY
        .get_or_init(|| Library::start().map_err(|err| format!("{err:#}")))
        .as_ref()
        .map_err(|err| anyhow!("{err}"))
}

impl Library {
    fn start() -> Result<Self> {
        let library = Self::load()?;
        // SAFETY: the function takes flags, of which there are none.
        ensure_ok(unsafe { (library.init)(0) }, "start CUDA")?;
        Ok(library)
    }

    fn load() -> Result<Self> {
        // The second is where NixOS keeps drivers, which FFmpeg knows by its
        // own search path.
        let library = [c"libcuda.so.1", c"/run/opengl-driver/lib/libcuda.so.1"]
            .into_iter()
            // SAFETY: opens a library by name.
            .map(|name| unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_NOW) })
            .find(|library| !library.is_null())
            .context("there is no libcuda.so.1")?;
        let symbol = |name: &CStr| {
            // SAFETY: the library is open and the name NUL-terminated.
            let symbol = unsafe { libc::dlsym(library, name.as_ptr().cast::<c_char>()) };
            ensure!(
                !symbol.is_null(),
                "libcuda has no {}",
                name.to_string_lossy()
            );
            Ok(symbol)
        };
        // SAFETY: the types are those of the CUDA driver API's functions.
        unsafe {
            Ok(Self {
                init: std::mem::transmute::<*mut c_void, unsafe extern "C" fn(c_uint) -> CuResult>(
                    symbol(c"cuInit")?,
                ),
                push: std::mem::transmute::<*mut c_void, unsafe extern "C" fn(CuContext) -> CuResult>(
                    symbol(c"cuCtxPushCurrent_v2")?,
                ),
                pop: std::mem::transmute::<
                    *mut c_void,
                    unsafe extern "C" fn(*mut CuContext) -> CuResult,
                >(symbol(c"cuCtxPopCurrent_v2")?),
                device: std::mem::transmute::<
                    *mut c_void,
                    unsafe extern "C" fn(*mut c_int) -> CuResult,
                >(symbol(c"cuCtxGetDevice")?),
                uuid: std::mem::transmute::<
                    *mut c_void,
                    unsafe extern "C" fn(*mut [u8; 16], c_int) -> CuResult,
                >(symbol(c"cuDeviceGetUuid")?),
                import: std::mem::transmute::<
                    *mut c_void,
                    unsafe extern "C" fn(
                        *mut CuExternalMemory,
                        *const HandleDescription,
                    ) -> CuResult,
                >(symbol(c"cuImportExternalMemory")?),
                map: std::mem::transmute::<
                    *mut c_void,
                    unsafe extern "C" fn(
                        *mut CuDevicePointer,
                        CuExternalMemory,
                        *const BufferDescription,
                    ) -> CuResult,
                >(symbol(c"cuExternalMemoryGetMappedBuffer")?),
                free: std::mem::transmute::<
                    *mut c_void,
                    unsafe extern "C" fn(CuDevicePointer) -> CuResult,
                >(symbol(c"cuMemFree_v2")?),
                destroy: std::mem::transmute::<
                    *mut c_void,
                    unsafe extern "C" fn(CuExternalMemory) -> CuResult,
                >(symbol(c"cuDestroyExternalMemory")?),
            })
        }
    }
}

fn ensure_ok(result: CuResult, what: &str) -> Result<()> {
    ensure!(result == 0, "{what}: CUDA error {result}");
    Ok(())
}

/// A CUDA context, and the description of BGR0 frames of one size in it.
pub(super) struct Cuda {
    library: &'static Library,
    context: CuContext,
    frames: *mut ff::AVBufferRef,
}

// SAFETY: CUDA contexts may be used from any thread that makes them current,
// which every call here does; FFmpeg's references are atomic.
unsafe impl Send for Cuda {}
unsafe impl Sync for Cuda {}

impl Cuda {
    /// Opens CUDA on the GPU with this Vulkan `uuid`.
    pub fn open(uuid: [u8; 16], (width, height): (u32, u32)) -> Result<Arc<Self>> {
        let library = library()?;
        let mut device = ptr::null_mut();
        // SAFETY: `device` is an out pointer; references are released below or
        // handed to `frames`.
        let (context, frames) = unsafe {
            check(
                ff::av_hwdevice_ctx_create(
                    &mut device,
                    ff::AVHWDeviceType::AV_HWDEVICE_TYPE_CUDA,
                    ptr::null(),
                    ptr::null_mut(),
                    0,
                ),
                "open CUDA",
            )?;
            let frames = ff::av_hwframe_ctx_alloc(device);
            let context = (*(*device).data.cast::<ff::AVHWDeviceContext>())
                .hwctx
                .cast::<ff::AVCUDADeviceContext>();
            let context = (*context).cuda_ctx.cast::<c_void>();
            ff::av_buffer_unref(&mut device);
            (context, frames)
        };
        ensure!(!frames.is_null(), "out of memory for CUDA frames");
        let cuda = Self {
            library,
            context,
            frames,
        };
        // SAFETY: the frames context is ours and not initialised yet.
        unsafe {
            let frames = (*cuda.frames).data.cast::<ff::AVHWFramesContext>();
            (*frames).format = ff::AVPixelFormat::AV_PIX_FMT_CUDA;
            (*frames).sw_format = ff::AVPixelFormat::AV_PIX_FMT_BGR0;
            (*frames).width = width as c_int;
            (*frames).height = height as c_int;
            check(ff::av_hwframe_ctx_init(cuda.frames), "describe CUDA frames")?;
        }
        let ours = cuda.current(|library| {
            let (mut device, mut uuid) = (0, [0; 16]);
            // SAFETY: both are out pointers and a context is current.
            unsafe {
                ensure_ok((library.device)(&mut device), "find the CUDA device")?;
                ensure_ok(
                    (library.uuid)(&mut uuid, device),
                    "identify the CUDA device",
                )?;
            }
            Ok(uuid)
        })?;
        if ours != uuid {
            bail!("CUDA uses another GPU than the compositor");
        }
        Ok(Arc::new(cuda))
    }

    fn current<T>(&self, work: impl FnOnce(&Library) -> Result<T>) -> Result<T> {
        // SAFETY: the context lives as long as `frames` does.
        ensure_ok(unsafe { (self.library.push)(self.context) }, "enter CUDA")?;
        let result = work(self.library);
        let mut popped = ptr::null_mut();
        // SAFETY: pops what was pushed above.
        unsafe { (self.library.pop)(&mut popped) };
        result
    }

    /// Makes `codec`, which is not open yet, take this context's frames.
    pub fn attach(&self, codec: *mut ff::AVCodecContext) -> Result<()> {
        // SAFETY: the codec takes its own reference.
        unsafe {
            (*codec).pix_fmt = ff::AVPixelFormat::AV_PIX_FMT_CUDA;
            (*codec).hw_frames_ctx = ff::av_buffer_ref(self.frames);
            ensure!(!(*codec).hw_frames_ctx.is_null(), "out of memory");
        }
        Ok(())
    }

    /// Imports `size` bytes of dedicated Vulkan memory.
    pub fn import(self: &Arc<Self>, memory: OwnedFd, size: u64) -> Result<CudaMemory> {
        let mut external = ptr::null_mut();
        let mut address = 0;
        self.current(|library| {
            let raw = memory.into_raw_fd();
            let handle = HandleDescription {
                kind: OPAQUE_FD,
                handle: [u64::from(raw as u32), 0],
                size,
                flags: DEDICATED,
                reserved: [0; 16],
            };
            let buffer = BufferDescription {
                offset: 0,
                size,
                flags: 0,
                reserved: [0; 16],
            };
            // SAFETY: the descriptions match the exported allocation. CUDA owns
            // the descriptor once the import succeeds.
            unsafe {
                if let Err(err) = ensure_ok(
                    (library.import)(&mut external, &handle),
                    "import a picture into CUDA",
                ) {
                    libc::close(raw);
                    return Err(err);
                }
                if let Err(err) = ensure_ok(
                    (library.map)(&mut address, external, &buffer),
                    "map a picture into CUDA",
                ) {
                    (library.destroy)(external);
                    return Err(err);
                }
            }
            Ok(())
        })?;
        Ok(CudaMemory {
            cuda: Arc::clone(self),
            external,
            address,
        })
    }
}

impl Drop for Cuda {
    fn drop(&mut self) {
        // SAFETY: the reference is ours.
        unsafe { ff::av_buffer_unref(&mut self.frames) };
    }
}

pub(super) struct CudaMemory {
    cuda: Arc<Cuda>,
    external: CuExternalMemory,
    address: CuDevicePointer,
}

// SAFETY: as for `Cuda`; the memory is only handed out as an address.
unsafe impl Send for CudaMemory {}
unsafe impl Sync for CudaMemory {}

impl CudaMemory {
    pub fn address(&self) -> *mut u8 {
        self.address as usize as *mut u8
    }

    /// Marks `frame`, which points into this memory, as being in CUDA's.
    pub fn describe(&self, frame: &Frame) -> Result<()> {
        // SAFETY: the frame is valid; it takes its own reference.
        unsafe {
            let raw = frame.as_ptr();
            (*raw).format = ff::AVPixelFormat::AV_PIX_FMT_CUDA as c_int;
            (*raw).hw_frames_ctx = ff::av_buffer_ref(self.cuda.frames);
            if (*raw).hw_frames_ctx.is_null() {
                return Err(anyhow!("out of memory")).context("describe a picture");
            }
        }
        Ok(())
    }
}

impl Drop for CudaMemory {
    fn drop(&mut self) {
        let released = self.cuda.current(|library| {
            // SAFETY: both are ours and no frame uses them any more. The
            // mapping goes first; it would outlive the import.
            unsafe {
                let unmapped = ensure_ok((library.free)(self.address), "unmap a picture");
                ensure_ok((library.destroy)(self.external), "release a picture")?;
                unmapped
            }
        });
        if let Err(err) = released {
            tracing::warn!(err = %err, "GPU memory was not released");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn descriptions_have_the_layout_of_the_c_header() {
        assert_eq!(std::mem::offset_of!(HandleDescription, handle), 8);
        assert_eq!(std::mem::offset_of!(HandleDescription, size), 24);
        assert_eq!(std::mem::offset_of!(HandleDescription, flags), 32);
        assert_eq!(size_of::<HandleDescription>(), 104);
        assert_eq!(size_of::<BufferDescription>(), 88);
    }
}
