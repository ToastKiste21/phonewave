//! Vulkan compute ISP for braun: the preview, and video while recording.
//!
//! Compiles `preview.wgsl` to SPIR-V once at startup and `video.wgsl` once
//! something records, imports V4L2 capture
//! buffers directly via DMA-BUF (`VK_KHR_external_memory_fd` +
//! `VK_EXT_external_memory_dma_buf`) when available, and falls back to a
//! persistent host-visible upload buffer otherwise.

use std::ffi::{CStr, CString};
use std::os::fd::RawFd;
use std::sync::{Arc, Mutex, OnceLock};

use ash::vk;

use crate::camera::{Camera, Pipeline, SHADING_NODES, turned};
use crate::isp::{self, CLIP_RAMP, PREVIEW_CELLS, Rendering, Stats, Tone, ZONES_X, ZONES_Y};
use crate::proto::nv12_bytes;

const SHADER_WGSL: &str = include_str!("preview.wgsl");
const WORKGROUP_SIZE: u32 = 16;
const VIDEO_WGSL: &str = include_str!("video.wgsl");
/// What a workgroup of `video.wgsl` covers, across and down.
const VIDEO_WORKGROUP: (u32, u32) = (32, 16);
/// The largest video, in pixels across and down.
const MAX_VIDEO: (u32, u32) = (1920, 1080);
const STATS_U32S: usize = 256 + ZONES_X * ZONES_Y * 4 + 1;

#[repr(C)]
#[derive(Clone, Copy)]
struct Params {
    dims0: [u32; 4],
    dims1: [u32; 4],
    dims2: [u32; 4],
    cell_dx: [u32; 4],
    cell_dy: [u32; 4],
    levels: [f32; 4],
    wb_dig: [f32; 4],
    ccm0: [f32; 4],
    ccm1: [f32; 4],
    ccm2: [f32; 4],
    shading: [[f32; 4]; SHADING_NODES],
}

const _: () = assert!(size_of::<Params>() == 3696);

/// `video.wgsl`'s parameters.
#[repr(C)]
#[derive(Clone, Copy)]
struct VideoParams {
    dims0: [u32; 4],
    dims1: [u32; 4],
    window: [f32; 4],
    cell_dx: [u32; 4],
    cell_dy: [u32; 4],
    levels: [f32; 4],
    wb_dig: [f32; 4],
    ccm0: [f32; 4],
    ccm1: [f32; 4],
    ccm2: [f32; 4],
    shading: [[f32; 4]; SHADING_NODES],
}

const _: () = assert!(size_of::<VideoParams>() == 3696);

/// Compiles a shader into SPIR-V 1.3 words for Vulkan 1.1.
fn compile_shader(source: &str) -> Result<Vec<u32>, String> {
    let module = naga::front::wgsl::parse_str(source)
        .map_err(|err| format!("wgsl parse failed: {}", err.emit_to_string(source)))?;
    let mut validator = naga::valid::Validator::new(
        naga::valid::ValidationFlags::all(),
        naga::valid::Capabilities::empty(),
    );
    let info = validator
        .validate(&module)
        .map_err(|err| format!("wgsl validation failed: {err}"))?;
    let options = naga::back::spv::Options {
        lang_version: (1, 3),
        flags: naga::back::spv::WriterFlags::empty(),
        zero_initialize_workgroup_memory: naga::back::spv::ZeroInitializeWorkgroupMemoryMode::None,
        ..naga::back::spv::Options::default()
    };
    naga::back::spv::write_vec(&module, &info, &options, None)
        .map_err(|err| format!("spir-v emit failed: {err}"))
}

/// Shared Vulkan device and compiled preview compute pipeline.
pub struct Gpu {
    _entry: ash::Entry,
    instance: ash::Instance,
    device: ash::Device,
    queue: Mutex<vk::Queue>,
    queue_family: u32,
    memory_properties: vk::PhysicalDeviceMemoryProperties,
    external_memory_fd: Option<ash::khr::external_memory_fd::Device>,
    descriptor_set_layout: vk::DescriptorSetLayout,
    pipeline_layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
    /// `video.wgsl`'s, once something recorded.
    video_pipeline: OnceLock<Result<vk::Pipeline, String>>,
    tone_buffer: vk::Buffer,
    tone_memory: vk::DeviceMemory,
    tone_size: vk::DeviceSize,
    device_name: String,
}

// SAFETY: All mutable Vulkan state (`queue`) is guarded by a Mutex; immutable
// Vulkan handles (`device`, `pipeline`, `tone_buffer`, etc.) are thread-safe
// for read/use per the Vulkan specification.
unsafe impl Send for Gpu {}
unsafe impl Sync for Gpu {}

impl Gpu {
    /// Initializes Vulkan on the first hardware GPU with a compute queue.
    pub fn new() -> Result<Arc<Self>, String> {
        // SAFETY: dynamically loads libvulkan.so.1 via ash.
        let entry = unsafe { ash::Entry::load() }.map_err(|err| format!("load vulkan: {err}"))?;

        let app_name = CString::new("braun").unwrap();
        let app_info = vk::ApplicationInfo::default()
            .application_name(&app_name)
            .api_version(vk::make_api_version(0, 1, 1, 0));
        let create_info = vk::InstanceCreateInfo::default().application_info(&app_info);

        // SAFETY: valid instance create info.
        let instance = unsafe { entry.create_instance(&create_info, None) }
            .map_err(|err| format!("create instance: {err}"))?;

        let init = (|| -> Result<Self, String> {
            // SAFETY: valid instance.
            let physical_devices = unsafe { instance.enumerate_physical_devices() }
                .map_err(|err| format!("enumerate devices: {err}"))?;

            let mut chosen = None;
            for pd in physical_devices {
                // SAFETY: valid physical device handle.
                let props = unsafe { instance.get_physical_device_properties(pd) };
                if props.device_type == vk::PhysicalDeviceType::CPU {
                    continue;
                }
                if props.api_version < vk::make_api_version(0, 1, 1, 0) {
                    continue;
                }
                // SAFETY: valid physical device handle.
                let families = unsafe { instance.get_physical_device_queue_family_properties(pd) };
                let Some(queue_family) = families.iter().position(|qf| {
                    qf.queue_count > 0 && qf.queue_flags.contains(vk::QueueFlags::COMPUTE)
                }) else {
                    continue;
                };
                let name = CStr::from_bytes_until_nul(
                    // SAFETY: device_name is an i8 array of fixed length.
                    unsafe {
                        std::slice::from_raw_parts(
                            props.device_name.as_ptr().cast::<u8>(),
                            props.device_name.len(),
                        )
                    },
                )
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|_| "unknown gpu".into());
                chosen = Some((pd, queue_family as u32, name));
                break;
            }

            let Some((physical_device, queue_family, device_name)) = chosen else {
                return Err("no Vulkan 1.1 hardware GPU with compute queue found".into());
            };

            // SAFETY: valid physical device handle.
            let exts = unsafe { instance.enumerate_device_extension_properties(physical_device) }
                .unwrap_or_default();
            let has_ext = |wanted: &CStr| {
                exts.iter().any(|ext| {
                    CStr::from_bytes_until_nul(
                        // SAFETY: extension_name is an i8 array of fixed length.
                        unsafe {
                            std::slice::from_raw_parts(
                                ext.extension_name.as_ptr().cast::<u8>(),
                                ext.extension_name.len(),
                            )
                        },
                    )
                    .is_ok_and(|name| name == wanted)
                })
            };

            let dmabuf_supported = has_ext(ash::khr::external_memory_fd::NAME)
                && has_ext(ash::ext::external_memory_dma_buf::NAME);

            let mut enabled_exts = Vec::new();
            if dmabuf_supported {
                enabled_exts.push(ash::khr::external_memory_fd::NAME.as_ptr());
                enabled_exts.push(ash::ext::external_memory_dma_buf::NAME.as_ptr());
            }

            let priorities = [1.0f32];
            let queue_infos = [vk::DeviceQueueCreateInfo::default()
                .queue_family_index(queue_family)
                .queue_priorities(&priorities)];
            let device_info = vk::DeviceCreateInfo::default()
                .queue_create_infos(&queue_infos)
                .enabled_extension_names(&enabled_exts);

            // SAFETY: valid device create info on chosen physical device.
            let device = unsafe { instance.create_device(physical_device, &device_info, None) }
                .map_err(|err| format!("create device: {err}"))?;

            // SAFETY: valid device and queue family index.
            let queue = unsafe { device.get_device_queue(queue_family, 0) };
            // SAFETY: valid physical device.
            let memory_properties =
                unsafe { instance.get_physical_device_memory_properties(physical_device) };

            let external_memory_fd = dmabuf_supported
                .then(|| ash::khr::external_memory_fd::Device::new(&instance, &device));

            let bindings = [
                vk::DescriptorSetLayoutBinding::default()
                    .binding(0)
                    .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                    .descriptor_count(1)
                    .stage_flags(vk::ShaderStageFlags::COMPUTE),
                vk::DescriptorSetLayoutBinding::default()
                    .binding(1)
                    .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                    .descriptor_count(1)
                    .stage_flags(vk::ShaderStageFlags::COMPUTE),
                vk::DescriptorSetLayoutBinding::default()
                    .binding(2)
                    .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                    .descriptor_count(1)
                    .stage_flags(vk::ShaderStageFlags::COMPUTE),
                vk::DescriptorSetLayoutBinding::default()
                    .binding(3)
                    .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                    .descriptor_count(1)
                    .stage_flags(vk::ShaderStageFlags::COMPUTE),
                vk::DescriptorSetLayoutBinding::default()
                    .binding(4)
                    .descriptor_type(vk::DescriptorType::UNIFORM_BUFFER)
                    .descriptor_count(1)
                    .stage_flags(vk::ShaderStageFlags::COMPUTE),
            ];
            let dsl_info = vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings);
            // SAFETY: valid descriptor set layout info.
            let descriptor_set_layout =
                unsafe { device.create_descriptor_set_layout(&dsl_info, None) }
                    .map_err(|err| format!("create descriptor set layout: {err}"))?;

            let set_layouts = [descriptor_set_layout];
            let pl_info = vk::PipelineLayoutCreateInfo::default().set_layouts(&set_layouts);
            // SAFETY: valid pipeline layout info.
            let pipeline_layout = unsafe { device.create_pipeline_layout(&pl_info, None) }
                .map_err(|err| format!("create pipeline layout: {err}"))?;

            let pipeline = compute_pipeline(&device, pipeline_layout, SHADER_WGSL)?;

            // Upload immutable tone LUT once into a GPU-readable buffer.
            let tone = Tone::new();
            let tone_u32: Vec<u32> = tone.lut().iter().map(|&v| v as u32).collect();
            let tone_bytes = (tone_u32.len() * size_of::<u32>()) as vk::DeviceSize;
            let tone_buf = MappedBuffer::create(
                &device,
                &memory_properties,
                tone_bytes,
                vk::BufferUsageFlags::STORAGE_BUFFER,
                true,
            )?;
            // SAFETY: tone_buf is mapped for at least tone_bytes.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    tone_u32.as_ptr().cast::<u8>(),
                    tone_buf.ptr,
                    tone_bytes as usize,
                );
            }
            tone_buf.flush(&device)?;
            let (tone_buffer, tone_memory) = tone_buf.into_unmapped(&device);

            Ok(Self {
                _entry: entry,
                instance: instance.clone(),
                device,
                queue: Mutex::new(queue),
                queue_family,
                memory_properties,
                external_memory_fd,
                descriptor_set_layout,
                pipeline_layout,
                pipeline,
                video_pipeline: OnceLock::new(),
                tone_buffer,
                tone_memory,
                tone_size: tone_bytes,
                device_name,
            })
        })();

        match init {
            Ok(gpu) => Ok(Arc::new(gpu)),
            Err(err) => {
                // SAFETY: instance was created above and no device survived.
                unsafe { instance.destroy_instance(None) };
                Err(err)
            }
        }
    }

    pub fn device_name(&self) -> &str {
        &self.device_name
    }

    pub fn supports_dmabuf(&self) -> bool {
        self.external_memory_fd.is_some()
    }

    /// Creates per-session Vulkan resources for streaming `camera`.
    pub fn open_session(
        self: &Arc<Self>,
        camera: &Camera,
        stride: usize,
        dmabufs: &[Option<(RawFd, usize)>],
        max_raw_bytes: usize,
    ) -> Result<GpuSession, String> {
        let out_bytes = isp::largest_preview(camera).max(4) as vk::DeviceSize;
        let stats_bytes = (STATS_U32S * size_of::<u32>()) as vk::DeviceSize;
        let params_bytes = size_of::<Params>() as vk::DeviceSize;

        let out_buf = MappedBuffer::create(
            &self.device,
            &self.memory_properties,
            out_bytes,
            vk::BufferUsageFlags::STORAGE_BUFFER,
            true,
        )?;
        let stats_buf = MappedBuffer::create(
            &self.device,
            &self.memory_properties,
            stats_bytes,
            vk::BufferUsageFlags::STORAGE_BUFFER,
            true,
        )?;
        let params_buf = MappedBuffer::create(
            &self.device,
            &self.memory_properties,
            params_bytes,
            vk::BufferUsageFlags::UNIFORM_BUFFER,
            true,
        )?;

        let raw_source = self.try_import_dmabufs(dmabufs).unwrap_or_else(|reason| {
            if self.external_memory_fd.is_some() {
                eprintln!(
                    "braun: {}: dmabuf import fell back to upload ({reason})",
                    camera.id
                );
            }
            RawSource::PendingUpload
        });

        let raw_source = match raw_source {
            RawSource::Dmabuf(imported) => RawSource::Dmabuf(imported),
            RawSource::PendingUpload => {
                let raw_size = (max_raw_bytes.max(4) + 3) & !3;
                let upload = MappedBuffer::create(
                    &self.device,
                    &self.memory_properties,
                    raw_size as vk::DeviceSize,
                    vk::BufferUsageFlags::STORAGE_BUFFER,
                    false,
                )?;
                RawSource::Upload(upload)
            }
            RawSource::Upload(upload) => RawSource::Upload(upload),
        };

        let (descriptor_pool, descriptor_sets) =
            self.descriptors(&raw_source, &out_buf, &stats_buf, &params_buf)?;

        let cp_info = vk::CommandPoolCreateInfo::default()
            .queue_family_index(self.queue_family)
            .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER);
        // SAFETY: valid command pool create info.
        let command_pool = unsafe { self.device.create_command_pool(&cp_info, None) }
            .map_err(|err| format!("create command pool: {err}"))?;

        let cb_info = vk::CommandBufferAllocateInfo::default()
            .command_pool(command_pool)
            .level(vk::CommandBufferLevel::PRIMARY)
            .command_buffer_count(1);
        // SAFETY: valid command buffer allocate info.
        let command_buffer = unsafe { self.device.allocate_command_buffers(&cb_info) }
            .map_err(|err| format!("allocate command buffer: {err}"))?[0];

        let fence_info = vk::FenceCreateInfo::default();
        // SAFETY: valid fence create info.
        let fence = unsafe { self.device.create_fence(&fence_info, None) }
            .map_err(|err| format!("create fence: {err}"))?;

        let mode = match &raw_source {
            RawSource::Dmabuf(_) => "dmabuf",
            RawSource::Upload(_) => "upload",
            RawSource::PendingUpload => unreachable!(),
        };
        eprintln!(
            "braun: {}: preview on {} (vulkan {mode})",
            camera.id, self.device_name
        );

        Ok(GpuSession {
            gpu: Arc::clone(self),
            stride,
            raw_source,
            out_buf,
            stats_buf,
            params_buf,
            descriptor_pool,
            descriptor_sets,
            command_pool,
            command_buffer,
            fence,
            video: None,
        })
    }

    /// A descriptor set for each raw buffer of `raw_source`, with the other
    /// buffers of a pass.
    fn descriptors(
        &self,
        raw_source: &RawSource,
        out_buf: &MappedBuffer,
        stats_buf: &MappedBuffer,
        params_buf: &MappedBuffer,
    ) -> Result<(vk::DescriptorPool, Vec<vk::DescriptorSet>), String> {
        let set_count = match raw_source {
            RawSource::Dmabuf(imported) => imported.len() as u32,
            RawSource::Upload(_) => 1,
            RawSource::PendingUpload => unreachable!(),
        };

        let pool_sizes = [
            vk::DescriptorPoolSize::default()
                .ty(vk::DescriptorType::STORAGE_BUFFER)
                .descriptor_count(set_count * 4),
            vk::DescriptorPoolSize::default()
                .ty(vk::DescriptorType::UNIFORM_BUFFER)
                .descriptor_count(set_count),
        ];
        let pool_info = vk::DescriptorPoolCreateInfo::default()
            .max_sets(set_count)
            .pool_sizes(&pool_sizes);
        // SAFETY: valid pool info.
        let descriptor_pool = unsafe { self.device.create_descriptor_pool(&pool_info, None) }
            .map_err(|err| format!("create descriptor pool: {err}"))?;

        let layouts = vec![self.descriptor_set_layout; set_count as usize];
        let alloc_info = vk::DescriptorSetAllocateInfo::default()
            .descriptor_pool(descriptor_pool)
            .set_layouts(&layouts);
        // SAFETY: valid descriptor set allocation info.
        let descriptor_sets = unsafe { self.device.allocate_descriptor_sets(&alloc_info) }
            .map_err(|err| format!("allocate descriptor sets: {err}"))?;

        for (index, &set) in descriptor_sets.iter().enumerate() {
            let (raw_buffer, raw_size) = match raw_source {
                RawSource::Dmabuf(imported) => (imported[index].buffer, imported[index].size),
                RawSource::Upload(upload) => (upload.buffer, upload.size),
                RawSource::PendingUpload => unreachable!(),
            };
            let raw_info = [vk::DescriptorBufferInfo::default()
                .buffer(raw_buffer)
                .offset(0)
                .range(raw_size)];
            let out_info = [vk::DescriptorBufferInfo::default()
                .buffer(out_buf.buffer)
                .offset(0)
                .range(out_buf.size)];
            let stats_info = [vk::DescriptorBufferInfo::default()
                .buffer(stats_buf.buffer)
                .offset(0)
                .range(stats_buf.size)];
            let tone_info = [vk::DescriptorBufferInfo::default()
                .buffer(self.tone_buffer)
                .offset(0)
                .range(self.tone_size)];
            let params_info = [vk::DescriptorBufferInfo::default()
                .buffer(params_buf.buffer)
                .offset(0)
                .range(params_buf.size)];
            let writes = [
                vk::WriteDescriptorSet::default()
                    .dst_set(set)
                    .dst_binding(0)
                    .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                    .buffer_info(&raw_info),
                vk::WriteDescriptorSet::default()
                    .dst_set(set)
                    .dst_binding(1)
                    .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                    .buffer_info(&out_info),
                vk::WriteDescriptorSet::default()
                    .dst_set(set)
                    .dst_binding(2)
                    .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                    .buffer_info(&stats_info),
                vk::WriteDescriptorSet::default()
                    .dst_set(set)
                    .dst_binding(3)
                    .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                    .buffer_info(&tone_info),
                vk::WriteDescriptorSet::default()
                    .dst_set(set)
                    .dst_binding(4)
                    .descriptor_type(vk::DescriptorType::UNIFORM_BUFFER)
                    .buffer_info(&params_info),
            ];
            // SAFETY: all referenced buffers and descriptor set are live.
            unsafe { self.device.update_descriptor_sets(&writes, &[]) };
        }
        Ok((descriptor_pool, descriptor_sets))
    }

    /// The pipeline of `video.wgsl`, compiled the first time.
    fn video_pipeline(&self) -> Result<vk::Pipeline, String> {
        self.video_pipeline
            .get_or_init(|| compute_pipeline(&self.device, self.pipeline_layout, VIDEO_WGSL))
            .clone()
    }

    fn try_import_dmabufs(&self, dmabufs: &[Option<(RawFd, usize)>]) -> Result<RawSource, String> {
        let Some(ext_fd) = &self.external_memory_fd else {
            return Err("VK_EXT_external_memory_dma_buf unavailable".into());
        };
        if dmabufs.is_empty() {
            return Err("no capture buffers".into());
        }
        let mut imported: Vec<ImportedBuffer> = Vec::with_capacity(dmabufs.len());
        for (index, entry) in dmabufs.iter().enumerate() {
            let Some((raw_fd, byte_len)) = *entry else {
                for buf in imported {
                    buf.destroy(&self.device);
                }
                return Err(format!("buffer {index} has no exported dmabuf"));
            };
            match self.import_one_dmabuf(ext_fd, raw_fd, byte_len) {
                Ok(buf) => imported.push(buf),
                Err(err) => {
                    for buf in imported {
                        buf.destroy(&self.device);
                    }
                    return Err(format!("buffer {index}: {err}"));
                }
            }
        }
        Ok(RawSource::Dmabuf(imported))
    }

    fn import_one_dmabuf(
        &self,
        ext_fd: &ash::khr::external_memory_fd::Device,
        raw_fd: RawFd,
        byte_len: usize,
    ) -> Result<ImportedBuffer, String> {
        let size = (byte_len & !3) as vk::DeviceSize;
        if size == 0 {
            return Err("zero-sized dmabuf".into());
        }
        let mut ext_buf_info = vk::ExternalMemoryBufferCreateInfo::default()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let buf_info = vk::BufferCreateInfo::default()
            .push_next(&mut ext_buf_info)
            .size(size)
            .usage(vk::BufferUsageFlags::STORAGE_BUFFER)
            .sharing_mode(vk::SharingMode::EXCLUSIVE);
        // SAFETY: valid buffer create info with external memory handle type.
        let buffer = unsafe { self.device.create_buffer(&buf_info, None) }
            .map_err(|err| format!("create external buffer: {err}"))?;

        // SAFETY: valid buffer.
        let mem_reqs = unsafe { self.device.get_buffer_memory_requirements(buffer) };

        // SAFETY: dup creates an independent fd whose ownership transfers to
        // Vulkan if and only if allocate_memory succeeds.
        let dup_fd = unsafe { libc::dup(raw_fd) };
        if dup_fd < 0 {
            // SAFETY: clean up buffer on failure.
            unsafe { self.device.destroy_buffer(buffer, None) };
            return Err(format!("dup dmabuf: {}", std::io::Error::last_os_error()));
        }

        let mut fd_props = vk::MemoryFdPropertiesKHR::default();
        // SAFETY: valid external memory fd handle and output struct.
        let props_res = unsafe {
            ext_fd.get_memory_fd_properties(
                vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT,
                dup_fd,
                &mut fd_props,
            )
        };
        if let Err(err) = props_res {
            // SAFETY: Vulkan did not take ownership of dup_fd.
            unsafe {
                libc::close(dup_fd);
                self.device.destroy_buffer(buffer, None);
            }
            return Err(format!("get_memory_fd_properties: {err}"));
        }

        let valid_bits = mem_reqs.memory_type_bits & fd_props.memory_type_bits;
        let memory_type_index = find_memory_type(
            &self.memory_properties,
            valid_bits,
            vk::MemoryPropertyFlags::DEVICE_LOCAL,
        )
        .or_else(|| {
            find_memory_type(
                &self.memory_properties,
                valid_bits,
                vk::MemoryPropertyFlags::empty(),
            )
        });
        let Some(memory_type_index) = memory_type_index else {
            // SAFETY: Vulkan did not take ownership of dup_fd.
            unsafe {
                libc::close(dup_fd);
                self.device.destroy_buffer(buffer, None);
            }
            return Err(format!("no compatible memory type (bits {valid_bits:#x})"));
        };

        let mut import_info = vk::ImportMemoryFdInfoKHR::default()
            .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT)
            .fd(dup_fd);
        let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().buffer(buffer);
        let alloc_info = vk::MemoryAllocateInfo::default()
            .push_next(&mut import_info)
            .push_next(&mut dedicated)
            .allocation_size(mem_reqs.size)
            .memory_type_index(memory_type_index);

        // SAFETY: valid import allocation info; Vulkan takes ownership of dup_fd on Ok.
        let memory = match unsafe { self.device.allocate_memory(&alloc_info, None) } {
            Ok(memory) => memory,
            Err(err) => {
                // SAFETY: allocate_memory failed so caller still owns dup_fd.
                unsafe {
                    libc::close(dup_fd);
                    self.device.destroy_buffer(buffer, None);
                }
                return Err(format!("allocate/import dmabuf memory: {err}"));
            }
        };

        // SAFETY: buffer and imported memory are valid and sized compatibly.
        if let Err(err) = unsafe { self.device.bind_buffer_memory(buffer, memory, 0) } {
            unsafe {
                self.device.destroy_buffer(buffer, None);
                self.device.free_memory(memory, None);
            }
            return Err(format!("bind dmabuf memory: {err}"));
        }

        Ok(ImportedBuffer {
            buffer,
            memory,
            size,
        })
    }
}

impl Drop for Gpu {
    fn drop(&mut self) {
        // SAFETY: destroying all Vulkan resources in reverse creation order
        // after waiting for device idle.
        unsafe {
            let _ = self.device.device_wait_idle();
            self.device.destroy_buffer(self.tone_buffer, None);
            self.device.free_memory(self.tone_memory, None);
            self.device.destroy_pipeline(self.pipeline, None);
            if let Some(Ok(pipeline)) = self.video_pipeline.get() {
                self.device.destroy_pipeline(*pipeline, None);
            }
            self.device
                .destroy_pipeline_layout(self.pipeline_layout, None);
            self.device
                .destroy_descriptor_set_layout(self.descriptor_set_layout, None);
            self.device.destroy_device(None);
            self.instance.destroy_instance(None);
        }
    }
}

/// Compiles the shader `source` into a compute pipeline.
fn compute_pipeline(
    device: &ash::Device,
    layout: vk::PipelineLayout,
    source: &str,
) -> Result<vk::Pipeline, String> {
    let spirv = compile_shader(source)?;
    let shader_info = vk::ShaderModuleCreateInfo::default().code(&spirv);
    // SAFETY: spirv was emitted and validated by naga.
    let shader_module = unsafe { device.create_shader_module(&shader_info, None) }
        .map_err(|err| format!("create shader module: {err}"))?;

    let entry_name = CString::new("main").unwrap();
    let stage = vk::PipelineShaderStageCreateInfo::default()
        .stage(vk::ShaderStageFlags::COMPUTE)
        .module(shader_module)
        .name(&entry_name);
    let cp_info = vk::ComputePipelineCreateInfo::default()
        .stage(stage)
        .layout(layout);
    // SAFETY: valid compute pipeline info.
    let pipeline_res =
        unsafe { device.create_compute_pipelines(vk::PipelineCache::null(), &[cp_info], None) };
    // SAFETY: shader module is no longer needed after pipeline creation.
    unsafe { device.destroy_shader_module(shader_module, None) };
    Ok(pipeline_res.map_err(|(_, err)| format!("create compute pipeline: {err}"))?[0])
}

struct ImportedBuffer {
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    size: vk::DeviceSize,
}

impl ImportedBuffer {
    fn destroy(self, device: &ash::Device) {
        // SAFETY: buffer and memory belong solely to this ImportedBuffer.
        unsafe {
            device.destroy_buffer(self.buffer, None);
            device.free_memory(self.memory, None);
        }
    }
}

enum RawSource {
    Dmabuf(Vec<ImportedBuffer>),
    Upload(MappedBuffer),
    PendingUpload,
}

struct MappedBuffer {
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    size: vk::DeviceSize,
    ptr: *mut u8,
    coherent: bool,
}

impl MappedBuffer {
    fn create(
        device: &ash::Device,
        mem_props: &vk::PhysicalDeviceMemoryProperties,
        size: vk::DeviceSize,
        usage: vk::BufferUsageFlags,
        prefer_cached: bool,
    ) -> Result<Self, String> {
        let buf_info = vk::BufferCreateInfo::default()
            .size(size)
            .usage(usage)
            .sharing_mode(vk::SharingMode::EXCLUSIVE);
        // SAFETY: valid buffer create info.
        let buffer = unsafe { device.create_buffer(&buf_info, None) }
            .map_err(|err| format!("create buffer: {err}"))?;
        // SAFETY: valid buffer.
        let reqs = unsafe { device.get_buffer_memory_requirements(buffer) };

        let preferences = if prefer_cached {
            [
                vk::MemoryPropertyFlags::HOST_VISIBLE
                    | vk::MemoryPropertyFlags::HOST_COHERENT
                    | vk::MemoryPropertyFlags::HOST_CACHED,
                vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_CACHED,
                vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
                vk::MemoryPropertyFlags::HOST_VISIBLE,
            ]
        } else {
            [
                vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
                vk::MemoryPropertyFlags::HOST_VISIBLE
                    | vk::MemoryPropertyFlags::HOST_COHERENT
                    | vk::MemoryPropertyFlags::HOST_CACHED,
                vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_CACHED,
                vk::MemoryPropertyFlags::HOST_VISIBLE,
            ]
        };

        let memory_type_index = preferences
            .iter()
            .find_map(|&flags| find_memory_type(mem_props, reqs.memory_type_bits, flags));
        let Some(memory_type_index) = memory_type_index else {
            // SAFETY: clean up buffer on failure.
            unsafe { device.destroy_buffer(buffer, None) };
            return Err("no host-visible Vulkan memory type".into());
        };
        let coherent = mem_props.memory_types[memory_type_index as usize]
            .property_flags
            .contains(vk::MemoryPropertyFlags::HOST_COHERENT);

        let alloc_info = vk::MemoryAllocateInfo::default()
            .allocation_size(reqs.size)
            .memory_type_index(memory_type_index);
        // SAFETY: valid allocation info.
        let memory = match unsafe { device.allocate_memory(&alloc_info, None) } {
            Ok(memory) => memory,
            Err(err) => {
                // SAFETY: clean up buffer on failure.
                unsafe { device.destroy_buffer(buffer, None) };
                return Err(format!("allocate buffer memory: {err}"));
            }
        };
        // SAFETY: valid buffer and memory.
        if let Err(err) = unsafe { device.bind_buffer_memory(buffer, memory, 0) } {
            unsafe {
                device.destroy_buffer(buffer, None);
                device.free_memory(memory, None);
            }
            return Err(format!("bind buffer memory: {err}"));
        }
        // SAFETY: memory is HOST_VISIBLE and freshly allocated.
        let ptr = match unsafe { device.map_memory(memory, 0, size, vk::MemoryMapFlags::empty()) } {
            Ok(ptr) => ptr.cast::<u8>(),
            Err(err) => {
                unsafe {
                    device.destroy_buffer(buffer, None);
                    device.free_memory(memory, None);
                }
                return Err(format!("map buffer memory: {err}"));
            }
        };

        Ok(Self {
            buffer,
            memory,
            size,
            ptr,
            coherent,
        })
    }

    fn flush(&self, device: &ash::Device) -> Result<(), String> {
        if self.coherent {
            return Ok(());
        }
        let range = [vk::MappedMemoryRange::default()
            .memory(self.memory)
            .offset(0)
            .size(vk::WHOLE_SIZE)];
        // SAFETY: memory is mapped and WHOLE_SIZE is valid for non-coherent flush.
        unsafe { device.flush_mapped_memory_ranges(&range) }
            .map_err(|err| format!("flush mapped memory: {err}"))
    }

    fn invalidate(&self, device: &ash::Device) -> Result<(), String> {
        if self.coherent {
            return Ok(());
        }
        let range = [vk::MappedMemoryRange::default()
            .memory(self.memory)
            .offset(0)
            .size(vk::WHOLE_SIZE)];
        // SAFETY: memory is mapped and WHOLE_SIZE is valid for non-coherent invalidate.
        unsafe { device.invalidate_mapped_memory_ranges(&range) }
            .map_err(|err| format!("invalidate mapped memory: {err}"))
    }

    fn into_unmapped(self, device: &ash::Device) -> (vk::Buffer, vk::DeviceMemory) {
        // SAFETY: memory is currently mapped.
        unsafe { device.unmap_memory(self.memory) };
        (self.buffer, self.memory)
    }

    fn destroy(self, device: &ash::Device) {
        // SAFETY: buffer and mapped memory belong solely to this MappedBuffer.
        unsafe {
            device.unmap_memory(self.memory);
            device.destroy_buffer(self.buffer, None);
            device.free_memory(self.memory, None);
        }
    }
}

fn find_memory_type(
    props: &vk::PhysicalDeviceMemoryProperties,
    type_bits: u32,
    required: vk::MemoryPropertyFlags,
) -> Option<u32> {
    (0..props.memory_type_count).find(|&idx| {
        (type_bits & (1 << idx)) != 0
            && props.memory_types[idx as usize]
                .property_flags
                .contains(required)
    })
}

/// Per-camera-session Vulkan compute runner.
pub struct GpuSession {
    gpu: Arc<Gpu>,
    stride: usize,
    raw_source: RawSource,
    out_buf: MappedBuffer,
    stats_buf: MappedBuffer,
    params_buf: MappedBuffer,
    descriptor_pool: vk::DescriptorPool,
    descriptor_sets: Vec<vk::DescriptorSet>,
    command_pool: vk::CommandPool,
    command_buffer: vk::CommandBuffer,
    fence: vk::Fence,
    video: Option<Video>,
}

/// What recording needs beside the preview's.
struct Video {
    pipeline: vk::Pipeline,
    width: u32,
    height: u32,
    out_buf: MappedBuffer,
    params_buf: MappedBuffer,
    descriptor_pool: vk::DescriptorPool,
    descriptor_sets: Vec<vk::DescriptorSet>,
}

impl Video {
    fn destroy(self, device: &ash::Device) {
        // SAFETY: no work with these is in flight: every submission is
        // waited for.
        unsafe { device.destroy_descriptor_pool(self.descriptor_pool, None) };
        self.out_buf.destroy(device);
        self.params_buf.destroy(device);
    }
}

impl GpuSession {
    /// Renders `raw_data` (or its imported DMA-BUF at `frame_index`) to the
    /// persistent BGRA output buffer and gathers AE/AWB statistics.
    pub fn preview(
        &mut self,
        frame_index: usize,
        raw_data: &[u8],
        camera: &Camera,
        rendering: &Rendering,
        digital: f32,
        zoom: f32,
    ) -> Result<(&[u8], usize, usize, Stats), String> {
        let cells_x = camera.width as usize / 2;
        let cells_y = camera.height as usize / 2;
        let (seen_x, seen_y) = isp::cropped(cells_x, cells_y, zoom);
        let (first_x, first_y) = ((cells_x - seen_x) / 2, (cells_y - seen_y) / 2);
        let step = seen_x.div_ceil(PREVIEW_CELLS).max(1);
        let width = seen_x / step;
        let height = seen_y / step;
        let (out_width, out_height) = turned(width, height, camera.rotation);
        let out_bytes = out_width * out_height * 4;
        if out_bytes > self.out_buf.size as usize {
            return Err("preview output exceeds allocated GPU buffer".into());
        }

        let cell = camera.bayer.cell();
        let black = camera.black;
        let scale = 1.0 / (1023.0 - black);
        let clip = camera.clip;
        let knee = clip - CLIP_RAMP;
        let has_shading = !camera.colour.shading.is_empty();
        let is_mtk = matches!(camera.pipeline, Pipeline::MtkSeninf { .. });
        let flags =
            u32::from(camera.mirror) | (u32::from(is_mtk) << 1) | (u32::from(has_shading) << 2);

        let mut shading = [[1.0f32; 4]; SHADING_NODES];
        if has_shading {
            for (dst, src) in shading.iter_mut().zip(&rendering.shading) {
                *dst = [src[0], src[1], src[2], 0.0];
            }
        }
        let m = rendering.ccm;
        let params = Params {
            dims0: [
                width as u32,
                height as u32,
                out_width as u32,
                out_height as u32,
            ],
            dims1: [
                self.stride as u32,
                first_x as u32,
                first_y as u32,
                step as u32,
            ],
            dims2: [cells_x as u32, cells_y as u32, camera.rotation, flags],
            cell_dx: [
                cell[0].0 as u32,
                cell[1].0 as u32,
                cell[2].0 as u32,
                cell[3].0 as u32,
            ],
            cell_dy: [
                cell[0].1 as u32,
                cell[1].1 as u32,
                cell[2].1 as u32,
                cell[3].1 as u32,
            ],
            levels: [black, scale, clip, knee],
            wb_dig: [rendering.wb[0], rendering.wb[1], rendering.wb[2], digital],
            ccm0: [m[0], m[1], m[2], 0.0],
            ccm1: [m[3], m[4], m[5], 0.0],
            ccm2: [m[6], m[7], m[8], 0.0],
            shading,
        };

        // SAFETY: params_buf is mapped and sized to size_of::<Params>().
        unsafe {
            std::ptr::copy_nonoverlapping(
                (&raw const params).cast::<u8>(),
                self.params_buf.ptr,
                size_of::<Params>(),
            );
        }
        self.params_buf.flush(&self.gpu.device)?;

        // SAFETY: stats_buf is mapped for STATS_U32S * 4 bytes.
        unsafe {
            std::ptr::write_bytes(self.stats_buf.ptr, 0, STATS_U32S * size_of::<u32>());
        }
        self.stats_buf.flush(&self.gpu.device)?;

        let descriptor_set = match &self.raw_source {
            RawSource::Dmabuf(_) => *self
                .descriptor_sets
                .get(frame_index)
                .ok_or_else(|| format!("frame index {frame_index} out of range"))?,
            RawSource::Upload(upload) => {
                if raw_data.len() > upload.size as usize {
                    return Err("raw frame exceeds upload buffer".into());
                }
                // SAFETY: upload is mapped and bounds-checked above.
                unsafe {
                    std::ptr::copy_nonoverlapping(raw_data.as_ptr(), upload.ptr, raw_data.len());
                }
                upload.flush(&self.gpu.device)?;
                self.descriptor_sets[0]
            }
            RawSource::PendingUpload => unreachable!(),
        };

        self.dispatch(
            self.gpu.pipeline,
            descriptor_set,
            (width as u32).div_ceil(WORKGROUP_SIZE),
            (height as u32).div_ceil(WORKGROUP_SIZE),
        )?;

        let device = &self.gpu.device;
        self.out_buf.invalidate(device)?;
        self.stats_buf.invalidate(device)?;

        // SAFETY: stats_buf is 4-byte aligned (Vulkan allocation) and holds STATS_U32S u32s.
        let stats_raw =
            unsafe { std::slice::from_raw_parts(self.stats_buf.ptr.cast::<u32>(), STATS_U32S) };
        let mut histogram = [0u32; 256];
        histogram.copy_from_slice(&stats_raw[..256]);
        let zone_count = ZONES_X * ZONES_Y;
        let mut zones = Vec::with_capacity(zone_count);
        let mut counts = Vec::with_capacity(zone_count);
        for z in 0..zone_count {
            let base = 256 + z * 4;
            zones.push([
                stats_raw[base] as f64 / 65536.0,
                stats_raw[base + 1] as f64 / 65536.0,
                stats_raw[base + 2] as f64 / 65536.0,
            ]);
            counts.push(stats_raw[base + 3]);
        }
        let luminance = stats_raw[256 + zone_count * 4] as f64 / 512.0;
        let stats_cells = (width.div_ceil(4) * height.div_ceil(4)) as u32;
        let stats = isp::stats_from_raw(&histogram, zones, counts, luminance, stats_cells);

        // SAFETY: out_buf is mapped for at least out_bytes and GPU writes are visible.
        let bgra = unsafe { std::slice::from_raw_parts(self.out_buf.ptr, out_bytes) };
        Ok((bgra, out_width, out_height, stats))
    }
}

impl GpuSession {
    /// Runs `pipeline` over `groups_x` x `groups_y` workgroups and waits for
    /// it.
    fn dispatch(
        &self,
        pipeline: vk::Pipeline,
        descriptor_set: vk::DescriptorSet,
        groups_x: u32,
        groups_y: u32,
    ) -> Result<(), String> {
        let device = &self.gpu.device;
        let cb = self.command_buffer;

        // SAFETY: command buffer is not in flight (fence was waited on previous frame).
        unsafe {
            device
                .reset_command_buffer(cb, vk::CommandBufferResetFlags::empty())
                .map_err(|err| format!("reset command buffer: {err}"))?;
            let begin = vk::CommandBufferBeginInfo::default()
                .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
            device
                .begin_command_buffer(cb, &begin)
                .map_err(|err| format!("begin command buffer: {err}"))?;

            // Invalidate GPU caches before reading host-updated buffers or a
            // ring-buffered V4L2 DMA-BUF rewritten by hardware since last use.
            let pre_barrier = [vk::MemoryBarrier::default()
                .src_access_mask(vk::AccessFlags::HOST_WRITE | vk::AccessFlags::MEMORY_WRITE)
                .dst_access_mask(vk::AccessFlags::SHADER_READ | vk::AccessFlags::SHADER_WRITE)];
            device.cmd_pipeline_barrier(
                cb,
                vk::PipelineStageFlags::HOST | vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                vk::PipelineStageFlags::COMPUTE_SHADER,
                vk::DependencyFlags::empty(),
                &pre_barrier,
                &[],
                &[],
            );

            device.cmd_bind_pipeline(cb, vk::PipelineBindPoint::COMPUTE, pipeline);
            device.cmd_bind_descriptor_sets(
                cb,
                vk::PipelineBindPoint::COMPUTE,
                self.gpu.pipeline_layout,
                0,
                &[descriptor_set],
                &[],
            );
            device.cmd_dispatch(
                cb,
                groups_x,
                groups_y,
                1,
            );

            let post_barrier = [vk::MemoryBarrier::default()
                .src_access_mask(vk::AccessFlags::SHADER_WRITE)
                .dst_access_mask(vk::AccessFlags::HOST_READ)];
            device.cmd_pipeline_barrier(
                cb,
                vk::PipelineStageFlags::COMPUTE_SHADER,
                vk::PipelineStageFlags::HOST,
                vk::DependencyFlags::empty(),
                &post_barrier,
                &[],
                &[],
            );

            device
                .end_command_buffer(cb)
                .map_err(|err| format!("end command buffer: {err}"))?;
            device
                .reset_fences(&[self.fence])
                .map_err(|err| format!("reset fence: {err}"))?;

            let cbs = [cb];
            let submit = [vk::SubmitInfo::default().command_buffers(&cbs)];
            let queue = self
                .gpu
                .queue
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            device
                .queue_submit(*queue, &submit, self.fence)
                .map_err(|err| format!("queue submit: {err}"))?;
            drop(queue);

            device
                .wait_for_fences(&[self.fence], true, 2_000_000_000)
                .map_err(|err| format!("wait fence: {err}"))?;
        }
        Ok(())
    }

    /// Gets ready to render video of `width` x `height` with `video`.
    pub fn record(&mut self, width: u32, height: u32) -> Result<(), String> {
        self.stop_recording();
        if width == 0 || height == 0 || !width.is_multiple_of(4) || !height.is_multiple_of(2) {
            return Err(format!("no video of {width}x{height}"));
        }
        if width > MAX_VIDEO.0 || height > MAX_VIDEO.1 {
            return Err(format!("no video larger than {}x{}", MAX_VIDEO.0, MAX_VIDEO.1));
        }
        let gpu = Arc::clone(&self.gpu);
        let pipeline = gpu.video_pipeline()?;
        let out_buf = MappedBuffer::create(
            &gpu.device,
            &gpu.memory_properties,
            nv12_bytes(width, height) as vk::DeviceSize,
            vk::BufferUsageFlags::STORAGE_BUFFER,
            true,
        )?;
        let params_buf = match MappedBuffer::create(
            &gpu.device,
            &gpu.memory_properties,
            size_of::<VideoParams>() as vk::DeviceSize,
            vk::BufferUsageFlags::UNIFORM_BUFFER,
            true,
        ) {
            Ok(buffer) => buffer,
            Err(error) => {
                out_buf.destroy(&gpu.device);
                return Err(error);
            }
        };
        match gpu.descriptors(&self.raw_source, &out_buf, &self.stats_buf, &params_buf) {
            Ok((descriptor_pool, descriptor_sets)) => {
                self.video = Some(Video {
                    pipeline,
                    width,
                    height,
                    out_buf,
                    params_buf,
                    descriptor_pool,
                    descriptor_sets,
                });
                Ok(())
            }
            Err(error) => {
                out_buf.destroy(&gpu.device);
                params_buf.destroy(&gpu.device);
                Err(error)
            }
        }
    }

    pub fn stop_recording(&mut self) {
        if let Some(video) = self.video.take() {
            video.destroy(&self.gpu.device);
        }
    }

    /// The frame `preview` just rendered, as video: the middle of what it
    /// shows, at the size `record` was given.
    pub fn video(
        &mut self,
        frame_index: usize,
        camera: &Camera,
        rendering: &Rendering,
        digital: f32,
        zoom: f32,
    ) -> Result<&[u8], String> {
        let video = self.video.as_ref().ok_or("nothing records")?;
        let params = video_params(
            camera,
            self.stride,
            (video.width, video.height),
            rendering,
            digital,
            zoom,
        );
        // SAFETY: params_buf is mapped and sized to size_of::<VideoParams>().
        unsafe {
            std::ptr::copy_nonoverlapping(
                (&raw const params).cast::<u8>(),
                video.params_buf.ptr,
                size_of::<VideoParams>(),
            );
        }
        video.params_buf.flush(&self.gpu.device)?;
        let set = match &self.raw_source {
            RawSource::Dmabuf(_) => *video
                .descriptor_sets
                .get(frame_index)
                .ok_or_else(|| format!("frame index {frame_index} out of range"))?,
            // `preview` left the frame in the upload buffer.
            _ => video.descriptor_sets[0],
        };
        self.dispatch(
            video.pipeline,
            set,
            video.width.div_ceil(VIDEO_WORKGROUP.0),
            video.height.div_ceil(VIDEO_WORKGROUP.1),
        )?;
        video.out_buf.invalidate(&self.gpu.device)?;
        // SAFETY: out_buf is mapped for an NV12 frame of this size and the
        // GPU's writes are visible.
        Ok(unsafe {
            std::slice::from_raw_parts(video.out_buf.ptr, nv12_bytes(video.width, video.height))
        })
    }
}

/// The middle of what the preview shows of `camera` at `zoom`, at the aspect
/// ratio of `size`, in cells: left, top, width and height.
fn window(camera: &Camera, size: (u32, u32), zoom: f32) -> [f32; 4] {
    let cells = (camera.width as usize / 2, camera.height as usize / 2);
    let (seen_x, seen_y) = isp::cropped(cells.0, cells.1, zoom);
    let scale = (seen_x as f32 / size.0 as f32).min(seen_y as f32 / size.1 as f32);
    let (width, height) = (size.0 as f32 * scale, size.1 as f32 * scale);
    [
        (cells.0 as f32 - width) / 2.0,
        (cells.1 as f32 - height) / 2.0,
        width,
        height,
    ]
}

fn video_params(
    camera: &Camera,
    stride: usize,
    size: (u32, u32),
    rendering: &Rendering,
    digital: f32,
    zoom: f32,
) -> VideoParams {
    let [left, top, width, height] = window(camera, size, zoom);
    let cell = camera.bayer.cell();
    let has_shading = !camera.colour.shading.is_empty();
    let is_mtk = matches!(camera.pipeline, Pipeline::MtkSeninf { .. });
    let mut shading = [[1.0f32; 4]; SHADING_NODES];
    if has_shading {
        for (dst, src) in shading.iter_mut().zip(&rendering.shading) {
            *dst = [src[0], src[1], src[2], 0.0];
        }
    }
    let m = rendering.ccm;
    let [r, g, b] = rendering.wb;
    VideoParams {
        dims0: [
            size.0,
            size.1,
            stride as u32,
            (u32::from(is_mtk) << 1) | (u32::from(has_shading) << 2),
        ],
        dims1: [camera.width / 2, camera.height / 2, 0, 0],
        window: [left, top, width / size.0 as f32, height / size.1 as f32],
        cell_dx: cell.map(|(x, _)| x as u32),
        cell_dy: cell.map(|(_, y)| y as u32),
        levels: [
            camera.black,
            1.0 / (1023.0 - camera.black),
            camera.clip,
            camera.clip - CLIP_RAMP,
        ],
        wb_dig: [r, g, b, digital],
        ccm0: [m[0], m[1], m[2], 0.0],
        ccm1: [m[3], m[4], m[5], 0.0],
        ccm2: [m[6], m[7], m[8], 0.0],
        shading,
    }
}

impl Drop for GpuSession {
    fn drop(&mut self) {
        // A job that timed out may still run, also one of the video's: wait
        // before anything it uses is released.
        // SAFETY: the device lives as long as `gpu`.
        let _ = unsafe { self.gpu.device.device_wait_idle() };
        self.stop_recording();
        let device = &self.gpu.device;
        // SAFETY: the queue is idle and nothing is submitted any more.
        unsafe {
            device.destroy_fence(self.fence, None);
            device.destroy_command_pool(self.command_pool, None);
            device.destroy_descriptor_pool(self.descriptor_pool, None);
        }
        let raw = std::mem::replace(&mut self.raw_source, RawSource::PendingUpload);
        match raw {
            RawSource::Dmabuf(imported) => {
                for buf in imported {
                    buf.destroy(device);
                }
            }
            RawSource::Upload(upload) => upload.destroy(device),
            RawSource::PendingUpload => {}
        }
        // Dummy-move MappedBuffers out via std::ptr::read? Better: destroy in place.
        // SAFETY: Drop runs once; out_buf, stats_buf, params_buf are never used again.
        unsafe {
            device.unmap_memory(self.out_buf.memory);
            device.destroy_buffer(self.out_buf.buffer, None);
            device.free_memory(self.out_buf.memory, None);
            device.unmap_memory(self.stats_buf.memory);
            device.destroy_buffer(self.stats_buf.buffer, None);
            device.free_memory(self.stats_buf.memory, None);
            device.unmap_memory(self.params_buf.memory);
            device.destroy_buffer(self.params_buf.buffer, None);
            device.free_memory(self.params_buf.memory, None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Gpu, compile_shader, window};
    use crate::camera::{Bayer, Camera, Colour, Facing, Pipeline, Shading, turned};
    use crate::isp::Rendering;

    /// The size of opal's main camera, 10 bits in the top of 16.
    fn camera(rotation: u32) -> Camera {
        Camera {
            id: "test".into(),
            model: "test".into(),
            name: "TEST".into(),
            entity: String::new(),
            media: Default::default(),
            phy: String::new(),
            pipeline: Pipeline::MtkSeninf {
                camsv: String::new(),
                video: String::new(),
            },
            facing: Facing::Back,
            role: None,
            zoom: None,
            width: 4080,
            height: 3072,
            bayer: Bayer::Grbg,
            black: 64.0,
            clip: 1000.0,
            line_us: 10.0,
            min_lines: 1,
            max_lines: 3000,
            line_step: 1,
            gain: None,
            gain_codes: 0..=0,
            max_gain: 1.0,
            rotation,
            mirror: false,
            lens: None,
            colour: Colour::untuned(),
            tuned: false,
            notes: Vec::new(),
        }
    }

    /// A scene that changes smoothly, so that a pixel of the preview and
    /// the pixels of the video there say the same: raw frame, `stride`
    /// bytes a row.
    fn scene(camera: &Camera, stride: usize) -> Vec<u8> {
        let (width, height) = (camera.width as usize, camera.height as usize);
        let packed = camera.pipeline == Pipeline::QcomCamss;
        let cell = camera.bayer.cell();
        let mut raw = vec![0u8; stride * height];
        for y in 0..height {
            for x in 0..width {
                let (u, v) = (x as f32 / width as f32, y as f32 / height as f32);
                let at = (x % 2, y % 2);
                let light = if at == cell[0] {
                    0.05 + 0.4 * u
                } else if at == cell[3] {
                    0.05 + 0.4 * v
                } else {
                    0.1 + 0.3 * (1.0 - u) * v
                };
                let code = (64.0 + light * 959.0) as u16;
                if packed {
                    let group = &mut raw[y * stride + x / 4 * 5..][..5];
                    group[x % 4] = (code >> 2) as u8;
                    group[4] |= ((code & 3) as u8) << (2 * (x % 4));
                } else {
                    raw[y * stride + 2 * x..][..2].copy_from_slice(&(code << 4).to_le_bytes());
                }
            }
        }
        raw
    }

    #[test]
    fn a_window_is_the_middle_at_the_videos_aspect() {
        let camera = camera(90);
        let [left, top, width, height] = window(&camera, (1280, 720), 1.0);
        assert_eq!((left, width), (0.0, 2040.0));
        assert!((height - 1147.5).abs() < 0.01 && (top - 194.25).abs() < 0.01);
        let [left, _, width, height] = window(&camera, (1280, 720), 2.0);
        assert_eq!((left, width), (510.0, 1020.0));
        assert!((height - 573.75).abs() < 0.01);
    }

    /// Renders one frame as a preview and as video and compares them where
    /// both show the same. Needs a GPU with Vulkan; without one it says so.
    #[test]
    fn video_shows_what_the_preview_shows() {
        let gpu = match Gpu::new() {
            Ok(gpu) => gpu,
            Err(error) => return eprintln!("skipped: {error}"),
        };
        for (rotation, zoom, size, bayer) in [
            (90, 1.0, (1280, 720), Bayer::Grbg),
            (270, 2.0, (1280, 720), Bayer::Rggb),
            (90, 1.0, (1920, 1080), Bayer::Bggr),
            (0, 1.3, (640, 480), Bayer::Gbrg),
            // Packed as Qualcomm's.
            (90, 1.0, (1280, 720), Bayer::Rggb),
        ] {
            let mut camera = camera(rotation);
            camera.bayer = bayer;
            if (rotation, zoom) == (90, 1.0) && matches!(bayer, Bayer::Rggb) {
                camera.pipeline = Pipeline::QcomCamss;
            }
            // The gains of a lens, with colours of their own.
            camera.colour.shading = vec![Shading {
                ct: 5000.0,
                gains: std::array::from_fn(|channel| {
                    std::array::from_fn(|node| {
                        let (x, y) = (node % 17, node / 17);
                        let away = (x as f32 - 8.0).powi(2) / 64.0 + (y as f32 - 6.0).powi(2) / 36.0;
                        1.0 + away * [0.5, 0.4, 0.6][channel]
                    })
                }),
            }];
            let stride = camera.width as usize * 2 + 32;
            let raw = scene(&camera, stride);
            let mut session = gpu
                .open_session(&camera, stride, &[], raw.len())
                .expect("a session");
            let rendering = Rendering::neutral(&camera.colour);
            let (preview, preview_width, preview_height, _) = session
                .preview(0, &raw, &camera, &rendering, 1.5, zoom)
                .expect("a preview");
            let preview = preview.to_vec();
            assert!(session.video(0, &camera, &rendering, 1.5, zoom).is_err());
            session.record(size.0, size.1).expect("recording");
            let nv12 = session
                .video(0, &camera, &rendering, 1.5, zoom)
                .expect("a video frame");
            let [left, top, seen, _] = window(&camera, size, zoom);
            let step = seen / size.0 as f32;
            let (w, h) = (size.0 as usize, size.1 as usize);
            let (lying_width, lying_height) = turned(preview_width, preview_height, rotation);
            let mut worst = 0.0f32;
            for y in (8..h - 8).step_by(37) {
                for x in (8..w - 8).step_by(41) {
                    let luma = nv12[y * w + x] as f32 - 16.0;
                    let at = w * h + y / 2 * w + x / 2 * 2;
                    let (cb, cr) = (nv12[at] as f32 - 128.0, nv12[at + 1] as f32 - 128.0);
                    let video = [
                        1.164384 * luma + 1.792741 * cr,
                        1.164384 * luma - 0.213249 * cb - 0.532909 * cr,
                        1.164384 * luma + 2.112402 * cb,
                    ];
                    // The same place on the lying preview, then turned.
                    let cells = (camera.width as f32 / 2.0, camera.height as f32 / 2.0);
                    let u = ((left + (x as f32 + 0.5) * step) / cells.0 - 0.5) * zoom + 0.5;
                    let v = ((top + (y as f32 + 0.5) * step) / cells.1 - 0.5) * zoom + 0.5;
                    let px = ((u * lying_width as f32) as usize).min(lying_width - 1);
                    let py = ((v * lying_height as f32) as usize).min(lying_height - 1);
                    let (ox, oy) =
                        crate::camera::place(px, py, lying_width, lying_height, rotation, false);
                    let bgra = &preview[(oy * preview_width + ox) * 4..][..4];
                    for channel in 0..3 {
                        worst = worst.max((video[channel] - bgra[2 - channel] as f32).abs());
                    }
                }
            }
            eprintln!("{rotation} {zoom}x {size:?} {bayer:?}: at most {worst:.1} of 255 apart");
            assert!(worst < 5.0, "{worst}");
            session.stop_recording();
        }
    }

    #[test]
    fn a_size_the_shader_cannot_pack_is_refused() {
        let gpu = match Gpu::new() {
            Ok(gpu) => gpu,
            Err(error) => return eprintln!("skipped: {error}"),
        };
        let camera = camera(90);
        let mut session = gpu.open_session(&camera, 8160, &[], 4).expect("a session");
        for (width, height) in [(0, 0), (1278, 720), (1280, 721), (3840, 2160)] {
            assert!(session.record(width, height).is_err());
        }
    }

    #[test]
    fn shader_compiles_to_spirv() {
        for source in [super::SHADER_WGSL, super::VIDEO_WGSL] {
            let words = compile_shader(source).expect("a shader must compile to SPIR-V");
            assert!(words.len() > 16);
            // SPIR-V magic number
            assert_eq!(words[0], 0x0723_0203);
        }
    }
}
