//! Pictures that stay on the GPU until the encoder has them.
//!
//! The compositor draws into images allocated here and shared as DMA-BUFs.
//! The GPU then copies the recorded part into plain memory that either CUDA or
//! the CPU reads. Unlike shared memory, this never makes the compositor wait
//! for a copy.

use std::ffi::CStr;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, ensure};
use ash::{ext, khr, vk};

use super::cuda::{Cuda, CudaMemory};

/// `DRM_FORMAT_XRGB8888`, "XR24".
pub(super) const XRGB8888: u32 = u32::from_le_bytes(*b"XR24");
const FORMAT: vk::Format = vk::Format::B8G8R8A8_UNORM;
const NVIDIA: u32 = 0x10de;
/// What both CUDA and the encoders accept as a row's alignment.
const ROW_ALIGNMENT: u32 = 256;
/// What encoders may read past the end of a picture.
const PADDING: u64 = 256;
const COPY_TIMEOUT_NS: u64 = 1_000_000_000;
const DRAW_TIMEOUT: Duration = Duration::from_secs(1);

const DEVICE_EXTENSIONS: [&CStr; 5] = [
    khr::external_memory_fd::NAME,
    ext::external_memory_dma_buf::NAME,
    ext::image_drm_format_modifier::NAME,
    ext::queue_family_foreign::NAME,
    ext::physical_device_drm::NAME,
];

/// The loader and the drivers set themselves up while the first instance is
/// made, and crash when another part of the process makes one at that moment.
/// So there is one instance, made once, and nothing is ever unloaded.
struct Vulkan {
    _entry: ash::Entry,
    instance: ash::Instance,
}

static VULKAN: OnceLock<Result<Vulkan, String>> = OnceLock::new();

/// Starts Vulkan if that was not tried yet.
pub(super) fn prepare() -> Result<()> {
    vulkan().map(drop)
}

fn vulkan() -> Result<&'static Vulkan> {
    VULKAN
        .get_or_init(|| Vulkan::start().map_err(|err| format!("{err:#}")))
        .as_ref()
        .map_err(|err| anyhow!("{err}"))
}

impl Vulkan {
    fn start() -> Result<Self> {
        // SAFETY: loads the system's Vulkan loader.
        let entry = unsafe { ash::Entry::load() }.context("Vulkan is not installed")?;
        let application = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_2);
        // Unloading the loader again could pull it from under someone else.
        std::mem::forget(entry.clone());
        // SAFETY: valid creation parameters; the instance lives as long as the
        // process does, or is destroyed below.
        let instance = unsafe {
            entry.create_instance(
                &vk::InstanceCreateInfo::default().application_info(&application),
                None,
            )
        }
        .context("start Vulkan")?;
        // Asking for the GPUs is what makes the drivers finish their setup.
        // SAFETY: the instance was just made, and nothing uses it yet.
        unsafe {
            if let Err(err) = instance.enumerate_physical_devices() {
                instance.destroy_instance(None);
                return Err(err).context("find a GPU");
            }
        }
        Ok(Self {
            _entry: entry,
            instance,
        })
    }
}

pub(super) struct Gpu {
    device: ash::Device,
    memory_fd: khr::external_memory_fd::Device,
    modifier: ext::image_drm_format_modifier::Device,
    memory: vk::PhysicalDeviceMemoryProperties,
    family: u32,
    queue: vk::Queue,
    pub uuid: [u8; 16],
    /// Layouts that both this GPU can share and the compositor can draw into.
    modifiers: Vec<u64>,
}

struct Opened {
    device: ash::Device,
    physical: vk::PhysicalDevice,
    family: u32,
    uuid: [u8; 16],
    modifiers: Vec<u64>,
}

impl Gpu {
    /// Opens the GPU the compositor draws with. `node` is its DRM device and
    /// `offered` the layouts the compositor takes for [`XRGB8888`].
    pub fn open(node: libc::dev_t, offered: &[u64]) -> Result<Arc<Self>> {
        let instance = &vulkan()?.instance;
        // SAFETY: the instance is never destroyed, and the device is destroyed
        // in `drop`.
        unsafe {
            let Opened {
                device,
                physical,
                family,
                uuid,
                modifiers,
            } = Self::open_device(instance, node, offered)?;
            Ok(Arc::new(Self {
                memory_fd: khr::external_memory_fd::Device::new(instance, &device),
                modifier: ext::image_drm_format_modifier::Device::new(instance, &device),
                memory: instance.get_physical_device_memory_properties(physical),
                queue: device.get_device_queue(family, 0),
                device,
                family,
                uuid,
                modifiers,
            }))
        }
    }

    /// # Safety
    /// `instance` must be valid.
    unsafe fn open_device(
        instance: &ash::Instance,
        node: libc::dev_t,
        offered: &[u64],
    ) -> Result<Opened> {
        // SAFETY: the instance is valid, and so is what it returns.
        unsafe {
            let physical = instance
                .enumerate_physical_devices()?
                .into_iter()
                .find(|&physical| has_node(instance, physical, node))
                .context("Vulkan does not know the compositor's GPU")?;
            let mut identity = vk::PhysicalDeviceIDProperties::default();
            let mut properties = vk::PhysicalDeviceProperties2::default().push_next(&mut identity);
            instance.get_physical_device_properties2(physical, &mut properties);
            let vendor = properties.properties.vendor_id;

            let families = instance.get_physical_device_queue_family_properties(physical);
            let only_copies = |family: &vk::QueueFamilyProperties| {
                family.queue_flags.contains(vk::QueueFlags::TRANSFER)
                    && !family
                        .queue_flags
                        .intersects(vk::QueueFlags::GRAPHICS | vk::QueueFlags::COMPUTE)
                    && family.min_image_transfer_granularity
                        == vk::Extent3D {
                            width: 1,
                            height: 1,
                            depth: 1,
                        }
            };
            // NVIDIA's copy engine works beside whatever is being drawn.
            let family = families
                .iter()
                .position(|family| vendor == NVIDIA && only_copies(family))
                .or_else(|| {
                    families
                        .iter()
                        .position(|family| family.queue_flags.contains(vk::QueueFlags::GRAPHICS))
                })
                .context("the GPU has no usable queue")? as u32;

            let modifiers = usable_modifiers(instance, physical, offered);
            ensure!(
                !modifiers.is_empty(),
                "the GPU and the compositor share no picture layout"
            );
            let queues = [vk::DeviceQueueCreateInfo::default()
                .queue_family_index(family)
                .queue_priorities(&[1.0])];
            let extensions = DEVICE_EXTENSIONS.map(CStr::as_ptr);
            let device = instance
                .create_device(
                    physical,
                    &vk::DeviceCreateInfo::default()
                        .queue_create_infos(&queues)
                        .enabled_extension_names(&extensions),
                    None,
                )
                .context("open the GPU")?;
            Ok(Opened {
                device,
                physical,
                family,
                uuid: identity.device_uuid,
                modifiers,
            })
        }
    }

    fn memory_type(&self, allowed: u32, wanted: &[vk::MemoryPropertyFlags]) -> Result<u32> {
        let types = self.memory.memory_types_as_slice();
        wanted
            .iter()
            .find_map(|&flags| {
                (0..types.len()).find(|&index| {
                    allowed & (1 << index) != 0 && types[index].property_flags.contains(flags)
                })
            })
            .map(|index| index as u32)
            .context("the GPU has no suitable memory")
    }
}

impl Drop for Gpu {
    fn drop(&mut self) {
        // SAFETY: every picture holds a reference, so nothing uses it.
        unsafe { self.device.destroy_device(None) };
    }
}

/// # Safety
/// `instance` and `physical` must be valid.
unsafe fn has_node(
    instance: &ash::Instance,
    physical: vk::PhysicalDevice,
    node: libc::dev_t,
) -> bool {
    // SAFETY: the caller's handles are valid.
    unsafe {
        let Ok(extensions) = instance.enumerate_device_extension_properties(physical) else {
            return false;
        };
        let has = |name: &CStr| {
            extensions
                .iter()
                .any(|extension| extension.extension_name_as_c_str() == Ok(name))
        };
        if !DEVICE_EXTENSIONS.into_iter().all(has) {
            return false;
        }
        let mut drm = vk::PhysicalDeviceDrmPropertiesEXT::default();
        let mut properties = vk::PhysicalDeviceProperties2::default().push_next(&mut drm);
        instance.get_physical_device_properties2(physical, &mut properties);
        let (major, minor) = (i64::from(libc::major(node)), i64::from(libc::minor(node)));
        (drm.has_render == vk::TRUE && (drm.render_major, drm.render_minor) == (major, minor))
            || (drm.has_primary == vk::TRUE
                && (drm.primary_major, drm.primary_minor) == (major, minor))
    }
}

const USAGE: vk::ImageUsageFlags = vk::ImageUsageFlags::from_raw(
    vk::ImageUsageFlags::TRANSFER_SRC.as_raw() | vk::ImageUsageFlags::COLOR_ATTACHMENT.as_raw(),
);

/// # Safety
/// `instance` and `physical` must be valid.
unsafe fn usable_modifiers(
    instance: &ash::Instance,
    physical: vk::PhysicalDevice,
    offered: &[u64],
) -> Vec<u64> {
    // SAFETY: the caller's handles are valid; the list is asked for its length
    // first and then filled.
    let known = unsafe {
        let mut list = vk::DrmFormatModifierPropertiesListEXT::default();
        let mut properties = vk::FormatProperties2::default().push_next(&mut list);
        instance.get_physical_device_format_properties2(physical, FORMAT, &mut properties);
        let count = list.drm_format_modifier_count as usize;
        let mut known = vec![vk::DrmFormatModifierPropertiesEXT::default(); count];
        let mut list = vk::DrmFormatModifierPropertiesListEXT::default()
            .drm_format_modifier_properties(&mut known);
        let mut properties = vk::FormatProperties2::default().push_next(&mut list);
        instance.get_physical_device_format_properties2(physical, FORMAT, &mut properties);
        known
    };
    known
        .iter()
        // Extra planes hold compression data, which not everyone can read.
        .filter(|known| known.drm_format_modifier_plane_count == 1)
        .map(|known| known.drm_format_modifier)
        .filter(|modifier| offered.contains(modifier))
        .filter(|&modifier| {
            let mut layout = vk::PhysicalDeviceImageDrmFormatModifierInfoEXT::default()
                .drm_format_modifier(modifier)
                .sharing_mode(vk::SharingMode::EXCLUSIVE);
            let mut shared = vk::PhysicalDeviceExternalImageFormatInfo::default()
                .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
            let info = vk::PhysicalDeviceImageFormatInfo2::default()
                .format(FORMAT)
                .ty(vk::ImageType::TYPE_2D)
                .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
                .usage(USAGE)
                .push_next(&mut layout)
                .push_next(&mut shared);
            let mut external = vk::ExternalImageFormatProperties::default();
            let mut properties = vk::ImageFormatProperties2::default().push_next(&mut external);
            // SAFETY: the caller's handles are valid.
            let supported = unsafe {
                instance.get_physical_device_image_format_properties2(
                    physical,
                    &info,
                    &mut properties,
                )
            };
            supported.is_ok()
                && external
                    .external_memory_properties
                    .external_memory_features
                    .contains(vk::ExternalMemoryFeatureFlags::EXPORTABLE)
        })
        .collect()
}

/// What the compositor needs to draw into a [`GpuPicture`].
pub(super) struct DmaBuf {
    pub fd: OwnedFd,
    pub offset: u32,
    pub stride: u32,
    pub modifier: u64,
}

enum Reader {
    Cuda(CudaMemory),
    /// Where the buffer is mapped.
    Cpu(*const u8),
}

/// An image the compositor draws into and the memory its recorded part is
/// copied to.
pub(super) struct GpuPicture {
    // Released before the Vulkan memory it was made from.
    reader: Option<Reader>,
    /// Of the copied part.
    pub stride: usize,
    /// All of the buffer.
    length: usize,
    /// The image as the compositor knows it.
    shared: Option<OwnedFd>,
    image: vk::Image,
    image_memory: vk::DeviceMemory,
    buffer: vk::Buffer,
    buffer_memory: vk::DeviceMemory,
    pool: vk::CommandPool,
    commands: vk::CommandBuffer,
    done: vk::Fence,
    gpu: Arc<Gpu>,
}

// SAFETY: only the capture thread records and submits work, and it does so
// only while nobody reads the buffer. The mapping is plain memory.
unsafe impl Send for GpuPicture {}
unsafe impl Sync for GpuPicture {}

impl GpuPicture {
    /// Makes a picture of `whole` pixels whose part `(x, y, width, height)` is
    /// copied out for `cuda`, or for the CPU without it.
    pub fn new(
        gpu: &Arc<Gpu>,
        whole: (u32, u32),
        part: (u32, u32, u32, u32),
        cuda: Option<&Arc<Cuda>>,
    ) -> Result<(Self, DmaBuf)> {
        let stride = (part.2 * 4).next_multiple_of(ROW_ALIGNMENT);
        // Null handles are valid to destroy, so an early return cleans up
        // through `drop`.
        let mut picture = Self {
            reader: None,
            stride: stride as usize,
            length: 0,
            shared: None,
            image: vk::Image::null(),
            image_memory: vk::DeviceMemory::null(),
            buffer: vk::Buffer::null(),
            buffer_memory: vk::DeviceMemory::null(),
            pool: vk::CommandPool::null(),
            commands: vk::CommandBuffer::null(),
            done: vk::Fence::null(),
            gpu: Arc::clone(gpu),
        };
        // SAFETY: called once each, in order, on the empty picture.
        unsafe {
            let dma_buf = picture.allocate_image(whole)?;
            picture.shared = Some(dma_buf.fd.try_clone()?);
            let length = u64::from(stride) * u64::from(part.3) + PADDING;
            picture.allocate_buffer(length, cuda)?;
            picture.length = length as usize;
            picture.record(part)?;
            Ok((picture, dma_buf))
        }
    }

    unsafe fn allocate_image(&mut self, (width, height): (u32, u32)) -> Result<DmaBuf> {
        let gpu = &self.gpu;
        let device = &gpu.device;
        let mut layouts = vk::ImageDrmFormatModifierListCreateInfoEXT::default()
            .drm_format_modifiers(&gpu.modifiers);
        let mut shared = vk::ExternalMemoryImageCreateInfo::default()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(FORMAT)
            .extent(vk::Extent3D {
                width,
                height,
                depth: 1,
            })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
            .usage(USAGE)
            .push_next(&mut layouts)
            .push_next(&mut shared);
        // SAFETY: valid parameters on a valid device; `self` owns the results.
        unsafe {
            self.image = device
                .create_image(&info, None)
                .context("create a shared picture")?;
            let needs = device.get_image_memory_requirements(self.image);
            let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(self.image);
            let mut export = vk::ExportMemoryAllocateInfo::default()
                .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
            self.image_memory = device
                .allocate_memory(
                    &vk::MemoryAllocateInfo::default()
                        .allocation_size(needs.size)
                        .memory_type_index(gpu.memory_type(
                            needs.memory_type_bits,
                            &[vk::MemoryPropertyFlags::DEVICE_LOCAL],
                        )?)
                        .push_next(&mut dedicated)
                        .push_next(&mut export),
                    None,
                )
                .context("allocate a shared picture")?;
            device.bind_image_memory(self.image, self.image_memory, 0)?;
            let mut chosen = vk::ImageDrmFormatModifierPropertiesEXT::default();
            gpu.modifier
                .get_image_drm_format_modifier_properties(self.image, &mut chosen)?;
            let plane = device.get_image_subresource_layout(
                self.image,
                vk::ImageSubresource::default()
                    .aspect_mask(vk::ImageAspectFlags::MEMORY_PLANE_0_EXT),
            );
            let fd = gpu.memory_fd.get_memory_fd(
                &vk::MemoryGetFdInfoKHR::default()
                    .memory(self.image_memory)
                    .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT),
            )?;
            Ok(DmaBuf {
                fd: OwnedFd::from_raw_fd(fd),
                offset: u32::try_from(plane.offset)?,
                stride: u32::try_from(plane.row_pitch)?,
                modifier: chosen.drm_format_modifier,
            })
        }
    }

    unsafe fn allocate_buffer(&mut self, size: u64, cuda: Option<&Arc<Cuda>>) -> Result<()> {
        let gpu = &self.gpu;
        let device = &gpu.device;
        let handle = vk::ExternalMemoryHandleTypeFlags::OPAQUE_FD;
        let mut shared = vk::ExternalMemoryBufferCreateInfo::default().handle_types(handle);
        let mut info = vk::BufferCreateInfo::default()
            .size(size)
            .usage(vk::BufferUsageFlags::TRANSFER_DST);
        if cuda.is_some() {
            info = info.push_next(&mut shared);
        }
        // SAFETY: valid parameters on a valid device; `self` owns the results.
        unsafe {
            self.buffer = device
                .create_buffer(&info, None)
                .context("create a picture buffer")?;
            let needs = device.get_buffer_memory_requirements(self.buffer);
            let wanted: &[vk::MemoryPropertyFlags] = if cuda.is_some() {
                &[vk::MemoryPropertyFlags::DEVICE_LOCAL]
            } else {
                // Encoders read every pixel, which is slow uncached.
                &[
                    vk::MemoryPropertyFlags::from_raw(
                        vk::MemoryPropertyFlags::HOST_VISIBLE.as_raw()
                            | vk::MemoryPropertyFlags::HOST_COHERENT.as_raw()
                            | vk::MemoryPropertyFlags::HOST_CACHED.as_raw(),
                    ),
                    vk::MemoryPropertyFlags::from_raw(
                        vk::MemoryPropertyFlags::HOST_VISIBLE.as_raw()
                            | vk::MemoryPropertyFlags::HOST_COHERENT.as_raw(),
                    ),
                ]
            };
            let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().buffer(self.buffer);
            let mut export = vk::ExportMemoryAllocateInfo::default().handle_types(handle);
            let mut allocation = vk::MemoryAllocateInfo::default()
                .allocation_size(needs.size)
                .memory_type_index(gpu.memory_type(needs.memory_type_bits, wanted)?)
                .push_next(&mut dedicated);
            if cuda.is_some() {
                allocation = allocation.push_next(&mut export);
            }
            self.buffer_memory = device
                .allocate_memory(&allocation, None)
                .context("allocate a picture buffer")?;
            device.bind_buffer_memory(self.buffer, self.buffer_memory, 0)?;
            self.reader = Some(match cuda {
                Some(cuda) => {
                    let fd = gpu.memory_fd.get_memory_fd(
                        &vk::MemoryGetFdInfoKHR::default()
                            .memory(self.buffer_memory)
                            .handle_type(handle),
                    )?;
                    Reader::Cuda(cuda.import(OwnedFd::from_raw_fd(fd), needs.size)?)
                }
                None => Reader::Cpu(
                    device
                        .map_memory(
                            self.buffer_memory,
                            0,
                            vk::WHOLE_SIZE,
                            vk::MemoryMapFlags::empty(),
                        )?
                        .cast_const()
                        .cast(),
                ),
            });
        }
        Ok(())
    }

    /// Records the copy once; every picture submits the same commands.
    unsafe fn record(&mut self, (x, y, width, height): (u32, u32, u32, u32)) -> Result<()> {
        let gpu = &self.gpu;
        let device = &gpu.device;
        let colour = vk::ImageSubresourceLayers::default()
            .aspect_mask(vk::ImageAspectFlags::COLOR)
            .layer_count(1);
        let barrier = vk::ImageMemoryBarrier::default()
            .image(self.image)
            .subresource_range(
                vk::ImageSubresourceRange::default()
                    .aspect_mask(vk::ImageAspectFlags::COLOR)
                    .level_count(1)
                    .layer_count(1),
            );
        // SAFETY: valid parameters on a valid device; `self` owns the results,
        // and the buffer holds `height` rows of `stride` bytes.
        unsafe {
            self.pool = device.create_command_pool(
                &vk::CommandPoolCreateInfo::default().queue_family_index(gpu.family),
                None,
            )?;
            self.done = device.create_fence(&vk::FenceCreateInfo::default(), None)?;
            let allocated = device.allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default()
                    .command_pool(self.pool)
                    .command_buffer_count(2),
            )?;
            let [prepare, copy] = allocated[..] else {
                return Err(anyhow!("the GPU gave no command buffers"));
            };

            // The compositor expects a picture in the general layout.
            device.begin_command_buffer(prepare, &vk::CommandBufferBeginInfo::default())?;
            device.cmd_pipeline_barrier(
                prepare,
                vk::PipelineStageFlags::TOP_OF_PIPE,
                vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[barrier
                    .old_layout(vk::ImageLayout::UNDEFINED)
                    .new_layout(vk::ImageLayout::GENERAL)
                    .src_queue_family_index(gpu.family)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_FOREIGN_EXT)],
            );
            device.end_command_buffer(prepare)?;
            self.commands = prepare;
            self.submit()?;

            device.begin_command_buffer(copy, &vk::CommandBufferBeginInfo::default())?;
            device.cmd_pipeline_barrier(
                copy,
                vk::PipelineStageFlags::TOP_OF_PIPE,
                vk::PipelineStageFlags::TRANSFER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[barrier
                    .old_layout(vk::ImageLayout::GENERAL)
                    .new_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
                    .src_queue_family_index(vk::QUEUE_FAMILY_FOREIGN_EXT)
                    .dst_queue_family_index(gpu.family)
                    .dst_access_mask(vk::AccessFlags::TRANSFER_READ)],
            );
            device.cmd_copy_image_to_buffer(
                copy,
                self.image,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                self.buffer,
                &[vk::BufferImageCopy::default()
                    .buffer_row_length(self.stride as u32 / 4)
                    .image_subresource(colour)
                    .image_offset(vk::Offset3D {
                        x: x as i32,
                        y: y as i32,
                        z: 0,
                    })
                    .image_extent(vk::Extent3D {
                        width,
                        height,
                        depth: 1,
                    })],
            );
            let written = vk::BufferMemoryBarrier::default()
                .buffer(self.buffer)
                .size(vk::WHOLE_SIZE)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                .dst_access_mask(vk::AccessFlags::HOST_READ);
            device.cmd_pipeline_barrier(
                copy,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::HOST | vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                vk::DependencyFlags::empty(),
                &[],
                &[written],
                &[barrier
                    .old_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
                    .new_layout(vk::ImageLayout::GENERAL)
                    .src_queue_family_index(gpu.family)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_FOREIGN_EXT)
                    .src_access_mask(vk::AccessFlags::TRANSFER_READ)],
            );
            device.end_command_buffer(copy)?;
            self.commands = copy;
        }
        Ok(())
    }

    /// Runs the recorded commands and waits for them.
    fn submit(&self) -> Result<()> {
        let device = &self.gpu.device;
        let commands = [self.commands];
        // SAFETY: the commands are recorded and no longer running, since every
        // submission is waited for before the next.
        unsafe {
            device.queue_submit(
                self.gpu.queue,
                &[vk::SubmitInfo::default().command_buffers(&commands)],
                self.done,
            )?;
            device
                .wait_for_fences(&[self.done], true, COPY_TIMEOUT_NS)
                .context("the GPU did not finish copying a picture")?;
            device.reset_fences(&[self.done])?;
        }
        Ok(())
    }

    /// Copies out what the compositor drew. Nobody may be reading the last
    /// copy any more.
    pub fn copy(&self) -> Result<()> {
        self.await_drawing()?;
        self.submit()
    }

    /// Some compositors hand a picture over while the GPU still draws it and
    /// leave a fence on the DMA-BUF, which Vulkan does not look at by itself.
    fn await_drawing(&self) -> Result<()> {
        match &self.shared {
            Some(shared) => await_readable(shared.as_fd(), DRAW_TIMEOUT)
                .context("the compositor did not finish drawing"),
            None => Ok(()),
        }
    }

    /// The copied part's memory, which may be the GPU's own address for it.
    pub fn span(&self) -> (*mut u8, usize) {
        let start = match &self.reader {
            Some(Reader::Cuda(memory)) => memory.address(),
            Some(Reader::Cpu(pixels)) => pixels.cast_mut(),
            None => std::ptr::null_mut(),
        };
        (start, self.length)
    }

    pub fn cuda(&self) -> Option<&CudaMemory> {
        match &self.reader {
            Some(Reader::Cuda(memory)) => Some(memory),
            _ => None,
        }
    }
}

fn await_readable(fd: BorrowedFd<'_>, timeout: Duration) -> Result<()> {
    let deadline = Instant::now() + timeout;
    let mut poll = libc::pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        // SAFETY: one live descriptor.
        let ready = unsafe { libc::poll(&mut poll, 1, left.as_millis() as i32) };
        if ready < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err.into());
        }
        ensure!(ready > 0, "it took too long");
        ensure!(
            poll.revents & libc::POLLIN != 0,
            "it reported {:#x}",
            poll.revents
        );
        return Ok(());
    }
}

impl Drop for GpuPicture {
    fn drop(&mut self) {
        self.reader = None;
        let device = &self.gpu.device;
        // SAFETY: the handles are ours or null. A copy that timed out may still
        // run, so wait for it.
        unsafe {
            let _ = device.device_wait_idle();
            device.destroy_fence(self.done, None);
            device.destroy_command_pool(self.pool, None);
            device.destroy_buffer(self.buffer, None);
            device.free_memory(self.buffer_memory, None);
            device.destroy_image(self.image, None);
            device.free_memory(self.image_memory, None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_readable_descriptor_counts_as_ready() {
        let short = Duration::from_millis(20);
        let (reader, writer) = std::io::pipe().unwrap();
        assert!(
            await_readable(reader.as_fd(), short).is_err(),
            "nothing yet"
        );
        std::io::Write::write_all(&mut &writer, b"x").unwrap();
        await_readable(reader.as_fd(), short).unwrap();

        // The writing end reports an error once nobody reads.
        drop(reader);
        let err = await_readable(writer.as_fd(), short).unwrap_err();
        assert!(err.to_string().contains("reported"), "{err}");
    }
}
