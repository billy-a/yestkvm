//! Windows Media Foundation H.264 low-latency encoder/decoder & D3D11VideoProcessor color converter.

use crate::{StreamCapabilities, VideoCodec};
use std::collections::HashMap;
use std::collections::VecDeque;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{RECT, VARIANT_BOOL};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_VIDEO_ENCODER, D3D11_BOX, D3D11_CPU_ACCESS_READ,
    D3D11_CPU_ACCESS_WRITE, D3D11_DECODER_PROFILE_HEVC_VLD_MAIN, D3D11_MAP_READ, D3D11_MAP_WRITE,
    D3D11_MAPPED_SUBRESOURCE, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING,
    D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_CONTENT_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC as _VPOV,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_STREAM,
    D3D11_VIDEO_USAGE_PLAYBACK_NORMAL, D3D11_VPIV_DIMENSION_TEXTURE2D,
    D3D11_VPOV_DIMENSION_TEXTURE2D, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
    ID3D11VideoContext, ID3D11VideoDevice, ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1};
use windows::Win32::Media::MediaFoundation::{
    CODECAPI_AVEncCommonMeanBitRate, CODECAPI_AVEncCommonRateControlMode,
    CODECAPI_AVEncMPVDefaultBPictureCount, CODECAPI_AVEncMPVGOPSize,
    CODECAPI_AVEncVideoForceKeyFrame, CODECAPI_AVLowLatencyMode, ICodecAPI, IMFActivate,
    IMFAttributes, IMFDXGIBuffer, IMFDXGIDeviceManager, IMFMediaBuffer, IMFMediaEventGenerator,
    IMFMediaType, IMFSample, IMFTransform, MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS,
    METransformHaveOutput, METransformNeedInput, MF_E_TRANSFORM_NEED_MORE_INPUT,
    MF_E_TRANSFORM_STREAM_CHANGE, MF_LOW_LATENCY, MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE,
    MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MINIMUM_DISPLAY_APERTURE,
    MF_MT_MPEG2_PROFILE, MF_MT_SUBTYPE, MF_SA_D3D11_AWARE, MF_TRANSFORM_ASYNC,
    MF_TRANSFORM_ASYNC_UNLOCK, MF_VERSION, MFCreateAttributes, MFCreateDXGIDeviceManager,
    MFCreateDXGISurfaceBuffer, MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample,
    MFCreateTransformActivate, MFGetAttributesAsBlob, MFGetAttributesAsBlobSize,
    MFInitAttributesFromBlob, MFMediaType_Video, MFSTARTUP_LITE, MFShutdown, MFStartup,
    MFT_CATEGORY_VIDEO_DECODER, MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_ADAPTER_LUID,
    MFT_ENUM_FLAG_ASYNCMFT, MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER,
    MFT_ENUM_FLAG_SYNCMFT, MFT_FRIENDLY_NAME_Attribute, MFT_MESSAGE_COMMAND_FLUSH,
    MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
    MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER, MFT_REGISTER_TYPE_INFO, MFTEnum2,
    MFTEnumEx, MFVideoArea, MFVideoFormat_H264, MFVideoFormat_HEVC, MFVideoFormat_NV12,
    MFVideoInterlace_Progressive, eAVEncCommonRateControlMode_CBR, eAVEncH264VProfile_Main,
    eAVEncH265VProfile_Main_420_8,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Variant::{
    VARIANT, VARIANT_0, VARIANT_0_0, VARIANT_0_0_0, VT_BOOL, VT_UI4,
};
use windows::core::{GUID, Interface, PWSTR};

const _KEEP_VPOV_IMPORT: fn() = || {
    let _ = std::mem::size_of::<_VPOV>();
};

fn pack_u64(hi: u32, lo: u32) -> u64 {
    (u64::from(hi) << 32) | u64::from(lo)
}

fn unpack_u64(val: u64) -> (u32, u32) {
    ((val >> 32) as u32, (val & 0xFFFF_FFFF) as u32)
}

fn variant_bool(val: bool) -> VARIANT {
    VARIANT {
        Anonymous: VARIANT_0 {
            Anonymous: std::mem::ManuallyDrop::new(VARIANT_0_0 {
                vt: VT_BOOL,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: VARIANT_0_0_0 {
                    boolVal: VARIANT_BOOL(if val { -1 } else { 0 }),
                },
            }),
        },
    }
}

fn variant_u32(val: u32) -> VARIANT {
    VARIANT {
        Anonymous: VARIANT_0 {
            Anonymous: std::mem::ManuallyDrop::new(VARIANT_0_0 {
                vt: VT_UI4,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: VARIANT_0_0_0 { ulVal: val },
            }),
        },
    }
}

/// Scoped `MFStartup` / `MFShutdown` lifetime guard (safe for concurrent refcounted sessions).
pub struct MfGuard(bool);

impl MfGuard {
    pub fn startup() -> Result<Self, String> {
        // SAFETY: Reference-counted Media Foundation initialization.
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_LITE) }
            .map_err(|e| format!("MFStartup failed: {e}"))?;
        Ok(Self(true))
    }
}

impl Drop for MfGuard {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: Matches `MFStartup` call cleanly.
            unsafe {
                let _ = MFShutdown();
            }
        }
    }
}

/// Creates a DXGI device manager bound to `device` for Media Foundation D3D11 acceleration.
pub fn create_dxgi_device_manager(device: &ID3D11Device) -> Result<IMFDXGIDeviceManager, String> {
    let mut reset_token = 0u32;
    let mut mgr = None;
    // SAFETY: Standard Media Foundation DXGI device manager creation.
    unsafe { MFCreateDXGIDeviceManager(&raw mut reset_token, &raw mut mgr) }
        .map_err(|e| format!("MFCreateDXGIDeviceManager: {e}"))?;
    let mgr = mgr.ok_or_else(|| "MFCreateDXGIDeviceManager returned None".to_string())?;
    // SAFETY: Binds our multithread-protected D3D11 device using `reset_token`.
    unsafe { mgr.ResetDevice(device, reset_token) }
        .map_err(|e| format!("IMFDXGIDeviceManager::ResetDevice: {e}"))?;
    Ok(mgr)
}

fn create_tex(
    device: &ID3D11Device,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
    bind: u32,
    staging_read: bool,
) -> Result<ID3D11Texture2D, String> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width.max(2),
        Height: height.max(2),
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: if staging_read {
            D3D11_USAGE_STAGING
        } else {
            D3D11_USAGE_DEFAULT
        },
        BindFlags: if staging_read { 0 } else { bind },
        CPUAccessFlags: if staging_read {
            D3D11_CPU_ACCESS_READ.0 as u32
        } else {
            0
        },
        MiscFlags: 0,
    };
    let mut tex = None;
    // SAFETY: Creates D3D11 texture with validated descriptor.
    unsafe { device.CreateTexture2D(&raw const desc, None, Some(&mut tex)) }
        .map_err(|e| format!("CreateTexture2D ({width}x{height}): {e}"))?;
    tex.ok_or_else(|| "CreateTexture2D returned None".into())
}

fn create_staging_upload_nv12(
    device: &ID3D11Device,
    width: u32,
    height: u32,
) -> Result<ID3D11Texture2D, String> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width.max(2),
        Height: height.max(2),
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_NV12,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
        MiscFlags: 0,
    };
    let mut tex = None;
    // SAFETY: Creates CPU-writable NV12 staging texture.
    unsafe { device.CreateTexture2D(&raw const desc, None, Some(&mut tex)) }
        .map_err(|e| format!("CreateTexture2D NV12 upload ({width}x{height}): {e}"))?;
    tex.ok_or_else(|| "CreateTexture2D NV12 upload returned None".into())
}

struct CachedProcessor {
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
}

/// GPU `ID3D11VideoProcessor` converter for BGRA↔NV12 scaling, cropping, and letterboxing,
/// with CPU fallback when `ID3D11VideoDevice` is unavailable (e.g., headless WARP).
pub struct D3D11VideoColorConverter {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    video_device: Option<ID3D11VideoDevice>,
    video_context: Option<ID3D11VideoContext>,
    vp: Option<CachedProcessor>,
    nv12_rt_tex: Option<(u32, u32, ID3D11Texture2D)>,
    nv12_read_tex: Option<(u32, u32, ID3D11Texture2D)>,
    nv12_write_tex: Option<(u32, u32, ID3D11Texture2D)>,
    bgra_read_tex: Option<(u32, u32, ID3D11Texture2D)>,
}

impl D3D11VideoColorConverter {
    pub fn new(device: ID3D11Device, context: ID3D11DeviceContext) -> Self {
        let video_device = device.cast::<ID3D11VideoDevice>().ok();
        let video_context = context.cast::<ID3D11VideoContext>().ok();
        Self {
            device,
            context,
            video_device,
            video_context,
            vp: None,
            nv12_rt_tex: None,
            nv12_read_tex: None,
            nv12_write_tex: None,
            bgra_read_tex: None,
        }
    }

    fn ensure_processor(
        &mut self,
        src_w: u32,
        src_h: u32,
        dst_w: u32,
        dst_h: u32,
    ) -> Option<(
        &ID3D11VideoDevice,
        &ID3D11VideoContext,
        &ID3D11VideoProcessorEnumerator,
        &ID3D11VideoProcessor,
    )> {
        let vd = self.video_device.as_ref()?;
        let vc = self.video_context.as_ref()?;
        let rebuild = match &self.vp {
            Some(c) => c.src_w != src_w || c.src_h != src_h || c.dst_w != dst_w || c.dst_h != dst_h,
            None => true,
        };
        if rebuild {
            let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: DXGI_RATIONAL {
                    Numerator: 60,
                    Denominator: 1,
                },
                InputWidth: src_w.max(2),
                InputHeight: src_h.max(2),
                OutputFrameRate: DXGI_RATIONAL {
                    Numerator: 60,
                    Denominator: 1,
                },
                OutputWidth: dst_w.max(2),
                OutputHeight: dst_h.max(2),
                Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
            };
            // SAFETY: Standard D3D11 video processor creation for progressive BGRA/NV12 blitting.
            let enumerator = unsafe { vd.CreateVideoProcessorEnumerator(&raw const desc) }.ok()?;
            let processor = unsafe { vd.CreateVideoProcessor(&enumerator, 0) }.ok()?;
            self.vp = Some(CachedProcessor {
                src_w,
                src_h,
                dst_w,
                dst_h,
                enumerator,
                processor,
            });
        }
        let cached = self.vp.as_ref()?;
        Some((vd, vc, &cached.enumerator, &cached.processor))
    }

    /// Converts & scales `src_bgra` `(src_w x src_h)` to a GPU `NV12` texture `(dst_w x dst_h)`
    /// AND also extracts contiguous CPU `NV12` bytes when `read_cpu` is true.
    pub fn convert_bgra_to_nv12(
        &mut self,
        src_bgra: &ID3D11Texture2D,
        src_w: u32,
        src_h: u32,
        dst_w: u32,
        dst_h: u32,
        read_cpu: bool,
    ) -> Result<(ID3D11Texture2D, Option<Vec<u8>>), String> {
        let (src_w, src_h) = crate::encode_source_size(src_w, src_h, dst_w, dst_h);
        let nv12_tex = match &self.nv12_rt_tex {
            Some((w, h, t)) if *w == dst_w && *h == dst_h => t.clone(),
            _ => {
                let t = create_tex(
                    &self.device,
                    dst_w,
                    dst_h,
                    DXGI_FORMAT_NV12,
                    (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_VIDEO_ENCODER.0) as u32,
                    false,
                )
                .or_else(|_| {
                    create_tex(
                        &self.device,
                        dst_w,
                        dst_h,
                        DXGI_FORMAT_NV12,
                        D3D11_BIND_RENDER_TARGET.0 as u32,
                        false,
                    )
                })?;
                self.nv12_rt_tex = Some((dst_w, dst_h, t.clone()));
                t
            }
        };

        let mut gpu_converted = false;
        let device = self.device.clone();
        if let Some((vd, vc, enumerator, processor)) =
            self.ensure_processor(src_w, src_h, dst_w, dst_h)
        {
            let vd = vd.clone();
            let vc = vc.clone();
            let enumerator = enumerator.clone();
            let processor = processor.clone();
            let in_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                FourCC: 0,
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                    Texture2D: Default::default(),
                },
            };
            let out_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                    Texture2D: Default::default(),
                },
            };
            let mut in_view = None;
            let mut out_view = None;
            // SAFETY: Valid D3D11 textures matching enumerator/processor lifetime.
            if unsafe {
                vd.CreateVideoProcessorInputView(
                    src_bgra,
                    &enumerator,
                    &raw const in_desc,
                    Some(&mut in_view),
                )
            }
            .is_ok()
                && unsafe {
                    vd.CreateVideoProcessorOutputView(
                        &nv12_tex,
                        &enumerator,
                        &raw const out_desc,
                        Some(&mut out_view),
                    )
                }
                .is_ok()
                && let (Some(iv), Some(ov)) = (in_view, out_view)
            {
                let src_rect = RECT {
                    left: 0,
                    top: 0,
                    right: src_w as i32,
                    bottom: src_h as i32,
                };
                let dst_rect = RECT {
                    left: 0,
                    top: 0,
                    right: dst_w as i32,
                    bottom: dst_h as i32,
                };
                let stream = D3D11_VIDEO_PROCESSOR_STREAM {
                    Enable: true.into(),
                    OutputIndex: 0,
                    InputFrameOrField: 0,
                    PastFrames: 0,
                    FutureFrames: 0,
                    ppPastSurfaces: null_mut(),
                    pInputSurface: std::mem::ManuallyDrop::new(Some(iv)),
                    ppFutureSurfaces: null_mut(),
                    ppPastSurfacesRight: null_mut(),
                    pInputSurfaceRight: std::mem::ManuallyDrop::new(None),
                    ppFutureSurfacesRight: null_mut(),
                };
                // SAFETY: GPU BGRA->NV12 conversion blits directly onto `nv12_tex`.
                unsafe {
                    vc.VideoProcessorSetStreamSourceRect(
                        &processor,
                        0,
                        true,
                        Some(&raw const src_rect),
                    );
                    vc.VideoProcessorSetStreamDestRect(
                        &processor,
                        0,
                        true,
                        Some(&raw const dst_rect),
                    );
                    vc.VideoProcessorSetOutputTargetRect(
                        &processor,
                        true,
                        Some(&raw const dst_rect),
                    );
                    let mut streams = [stream];
                    let blt = vc.VideoProcessorBlt(&processor, &ov, 0, &streams);
                    // The struct field is `ManuallyDrop`, so release the input view ourselves.
                    std::mem::ManuallyDrop::drop(&mut streams[0].pInputSurface);
                    gpu_converted = blt.is_ok();
                }
            }
        }
        let _ = device;

        if !gpu_converted {
            // WARP / VM CPU fallback: read BGRA, convert to NV12 on CPU, optionally upload NV12.
            let nv12_bytes =
                self.cpu_bgra_tex_to_nv12_bytes(src_bgra, src_w, src_h, dst_w, dst_h)?;
            if !read_cpu {
                self.upload_nv12_bytes_to_tex(&nv12_bytes, dst_w, dst_h, &nv12_tex)?;
                return Ok((nv12_tex, None));
            }
            return Ok((nv12_tex, Some(nv12_bytes)));
        }

        if !read_cpu {
            return Ok((nv12_tex, None));
        }

        let stage = match &self.nv12_read_tex {
            Some((w, h, t)) if *w == dst_w && *h == dst_h => t.clone(),
            _ => {
                let t = create_tex(&self.device, dst_w, dst_h, DXGI_FORMAT_NV12, 0, true)?;
                self.nv12_read_tex = Some((dst_w, dst_h, t.clone()));
                t
            }
        };
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: Copies downscaled NV12 GPU texture to staging and reads packed Y + UV planes.
        unsafe {
            self.context.CopyResource(&stage, &nv12_tex);
            self.context
                .Map(&stage, 0, D3D11_MAP_READ, 0, Some(&raw mut mapped))
                .map_err(|e| format!("Map NV12 staging read: {e}"))?;
        }
        let pitch = mapped.RowPitch as usize;
        let y_h = dst_h as usize;
        let uv_h = y_h / 2;
        let row_bytes = dst_w as usize;
        let mut out = vec![0u8; row_bytes * (y_h + uv_h)];
        // SAFETY: `mapped.pData` covers `(y_h + uv_h) * pitch` bytes cleanly.
        unsafe {
            let base = mapped.pData.cast::<u8>();
            for row in 0..(y_h + uv_h) {
                std::ptr::copy_nonoverlapping(
                    base.add(row * pitch),
                    out.as_mut_ptr().add(row * row_bytes),
                    row_bytes,
                );
            }
            self.context.Unmap(&stage, 0);
        }
        Ok((nv12_tex, Some(out)))
    }

    fn cpu_bgra_tex_to_nv12_bytes(
        &mut self,
        src_bgra: &ID3D11Texture2D,
        src_w: u32,
        src_h: u32,
        dst_w: u32,
        dst_h: u32,
    ) -> Result<Vec<u8>, String> {
        let mut src_desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: Reads texture size.
        unsafe { src_bgra.GetDesc(&raw mut src_desc) };
        let stage = match &self.bgra_read_tex {
            Some((w, h, t)) if *w == src_desc.Width && *h == src_desc.Height => t.clone(),
            _ => {
                let t = create_tex(
                    &self.device,
                    src_desc.Width,
                    src_desc.Height,
                    DXGI_FORMAT_B8G8R8A8_UNORM,
                    0,
                    true,
                )?;
                self.bgra_read_tex = Some((src_desc.Width, src_desc.Height, t.clone()));
                t
            }
        };
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: Copies BGRA texture to staging and reads rows cleanly.
        unsafe {
            self.context.CopyResource(&stage, src_bgra);
            self.context
                .Map(&stage, 0, D3D11_MAP_READ, 0, Some(&raw mut mapped))
                .map_err(|e| format!("Map BGRA staging read: {e}"))?;
        }
        let pitch = mapped.RowPitch as usize;
        let bgra_slice = unsafe {
            std::slice::from_raw_parts(mapped.pData.cast::<u8>(), pitch * (src_h as usize))
        };
        let nv12 = bgra_to_nv12_cpu(bgra_slice, pitch, src_w, src_h, dst_w, dst_h);
        // SAFETY: Balances `Map`.
        unsafe {
            self.context.Unmap(&stage, 0);
        }
        Ok(nv12)
    }

    fn upload_nv12_bytes_to_tex(
        &mut self,
        nv12: &[u8],
        width: u32,
        height: u32,
        dst_tex: &ID3D11Texture2D,
    ) -> Result<(), String> {
        let stage = match &self.nv12_write_tex {
            Some((w, h, t)) if *w == width && *h == height => t.clone(),
            _ => {
                let t = create_staging_upload_nv12(&self.device, width, height)?;
                self.nv12_write_tex = Some((width, height, t.clone()));
                t
            }
        };
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: Uploads packed Y + UV planes into staging NV12 texture then copies to GPU texture.
        unsafe {
            self.context
                .Map(&stage, 0, D3D11_MAP_WRITE, 0, Some(&raw mut mapped))
                .map_err(|e| format!("Map NV12 staging write: {e}"))?;
            let pitch = mapped.RowPitch as usize;
            let row_bytes = width as usize;
            let rows = (height as usize) + (height as usize) / 2;
            let dst_base = mapped.pData.cast::<u8>();
            for row in 0..rows {
                let src_off = row * row_bytes;
                if src_off + row_bytes <= nv12.len() {
                    std::ptr::copy_nonoverlapping(
                        nv12.as_ptr().add(src_off),
                        dst_base.add(row * pitch),
                        row_bytes,
                    );
                }
            }
            self.context.Unmap(&stage, 0);
            self.context.CopyResource(dst_tex, &stage);
        }
        Ok(())
    }

    /// Blits a decoded NV12 GPU texture (or CPU bytes) onto `dst_bgra` backbuffer cleanly.
    pub fn present_nv12_to_bgra(
        &mut self,
        frame: &DecodedVideoFrame,
        dst_bgra: &ID3D11Texture2D,
        dst_w: u32,
        dst_h: u32,
        viewport: (i32, i32, i32, i32),
    ) -> Result<(), String> {
        let (nv12_tex, subres, src_w, src_h, crop) = match frame {
            DecodedVideoFrame::GpuTexture {
                texture,
                subresource,
                tex_width,
                tex_height,
                crop,
            } => (
                texture.clone(),
                *subresource,
                *tex_width,
                *tex_height,
                *crop,
            ),
            DecodedVideoFrame::CpuNv12 {
                width,
                height,
                crop,
                data,
            } => {
                let gpu_tex = match &self.nv12_rt_tex {
                    Some((w, h, t)) if *w == *width && *h == *height => t.clone(),
                    _ => {
                        let t = create_tex(
                            &self.device,
                            *width,
                            *height,
                            DXGI_FORMAT_NV12,
                            D3D11_BIND_RENDER_TARGET.0 as u32,
                            false,
                        )?;
                        self.nv12_rt_tex = Some((*width, *height, t.clone()));
                        t
                    }
                };
                self.upload_nv12_bytes_to_tex(data, *width, *height, &gpu_tex)?;
                (gpu_tex, 0, *width, *height, *crop)
            }
        };

        if let Some((vd, vc, enumerator, processor)) =
            self.ensure_processor(src_w, src_h, dst_w, dst_h)
        {
            let vd = vd.clone();
            let vc = vc.clone();
            let enumerator = enumerator.clone();
            let processor = processor.clone();
            let in_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                FourCC: 0,
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                    Texture2D: windows::Win32::Graphics::Direct3D11::D3D11_TEX2D_VPIV {
                        MipSlice: 0,
                        ArraySlice: subres,
                    },
                },
            };
            let out_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                    Texture2D: Default::default(),
                },
            };
            let mut in_view = None;
            let mut out_view = None;
            // SAFETY: Valid D3D11 NV12 & BGRA views matching enumerator lifetime.
            if unsafe {
                vd.CreateVideoProcessorInputView(
                    &nv12_tex,
                    &enumerator,
                    &raw const in_desc,
                    Some(&mut in_view),
                )
            }
            .is_ok()
                && unsafe {
                    vd.CreateVideoProcessorOutputView(
                        dst_bgra,
                        &enumerator,
                        &raw const out_desc,
                        Some(&mut out_view),
                    )
                }
                .is_ok()
                && let (Some(iv), Some(ov)) = (in_view, out_view)
            {
                let src_rect = RECT {
                    left: crop.0,
                    top: crop.1,
                    right: crop.0 + crop.2,
                    bottom: crop.1 + crop.3,
                };
                let dst_rect = RECT {
                    left: viewport.0,
                    top: viewport.1,
                    right: viewport.0 + viewport.2,
                    bottom: viewport.1 + viewport.3,
                };
                let target_rect = RECT {
                    left: 0,
                    top: 0,
                    right: dst_w as i32,
                    bottom: dst_h as i32,
                };
                let stream = D3D11_VIDEO_PROCESSOR_STREAM {
                    Enable: true.into(),
                    OutputIndex: 0,
                    InputFrameOrField: 0,
                    PastFrames: 0,
                    FutureFrames: 0,
                    ppPastSurfaces: null_mut(),
                    pInputSurface: std::mem::ManuallyDrop::new(Some(iv)),
                    ppFutureSurfaces: null_mut(),
                    ppPastSurfacesRight: null_mut(),
                    pInputSurfaceRight: std::mem::ManuallyDrop::new(None),
                    ppFutureSurfacesRight: null_mut(),
                };
                // SAFETY: Blits NV12 directly to swapchain BGRA backbuffer.
                unsafe {
                    vc.VideoProcessorSetStreamSourceRect(
                        &processor,
                        0,
                        true,
                        Some(&raw const src_rect),
                    );
                    vc.VideoProcessorSetStreamDestRect(
                        &processor,
                        0,
                        true,
                        Some(&raw const dst_rect),
                    );
                    vc.VideoProcessorSetOutputTargetRect(
                        &processor,
                        true,
                        Some(&raw const target_rect),
                    );
                    let mut streams = [stream];
                    let blt = vc.VideoProcessorBlt(&processor, &ov, 0, &streams);
                    // The struct field is `ManuallyDrop`, so release the input view ourselves.
                    std::mem::ManuallyDrop::drop(&mut streams[0].pInputSurface);
                    if blt.is_ok() {
                        return Ok(());
                    }
                }
            }
        }

        // Fallback if `ID3D11VideoProcessor` is unavailable (WARP): convert CPU NV12 -> BGRA + UpdateSubresource.
        if let DecodedVideoFrame::CpuNv12 {
            width,
            height,
            crop,
            data,
        } = frame
        {
            let bgra = nv12_to_bgra_cpu(
                data,
                *width,
                *height,
                crop.0,
                crop.1,
                crop.2,
                crop.3,
                viewport.2.max(1) as u32,
                viewport.3.max(1) as u32,
            );
            let box_dst = D3D11_BOX {
                left: viewport.0.max(0) as u32,
                top: viewport.1.max(0) as u32,
                front: 0,
                right: (viewport.0.max(0) + viewport.2.max(1)) as u32,
                bottom: (viewport.1.max(0) + viewport.3.max(1)) as u32,
                back: 1,
            };
            let row_pitch = (viewport.2.max(1) as u32) * 4;
            // SAFETY: `bgra` exactly covers `box_dst` pixel region.
            unsafe {
                self.context.UpdateSubresource(
                    dst_bgra,
                    0,
                    Some(&raw const box_dst),
                    bgra.as_ptr().cast(),
                    row_pitch,
                    row_pitch * (viewport.3.max(1) as u32),
                );
            }
            return Ok(());
        }
        Err("GPU VideoProcessorBlt failed on GPU decoded texture".into())
    }
}

/// Fast CPU BT.709 BGRA -> NV12 converter with nearest-neighbor scaling (used for WARP/testing fallback).
pub fn bgra_to_nv12_cpu(
    bgra: &[u8],
    bgra_pitch: usize,
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
) -> Vec<u8> {
    let w = (dst_w & !1).max(2) as usize;
    let h = (dst_h & !1).max(2) as usize;
    let mut out = vec![0u8; w * h + w * (h / 2)];
    let (y_plane, uv_plane) = out.split_at_mut(w * h);

    for dy in 0..h {
        let sy = (dy * (src_h.max(1) as usize)) / h;
        let src_row = sy * bgra_pitch;
        let y_row = dy * w;
        let uv_row = (dy / 2) * w;
        for dx in 0..w {
            let sx = (dx * (src_w.max(1) as usize)) / w;
            let idx = src_row + sx * 4;
            let (b, g, r) = if idx + 3 < bgra.len() {
                (
                    i32::from(bgra[idx]),
                    i32::from(bgra[idx + 1]),
                    i32::from(bgra[idx + 2]),
                )
            } else {
                (0, 0, 0)
            };
            let y = ((66 * r + 129 * g + 25 * b + 128) >> 8) + 16;
            y_plane[y_row + dx] = y.clamp(0, 255) as u8;
            if (dy & 1) == 0 && (dx & 1) == 0 {
                let u = ((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128;
                let v = ((112 * r - 94 * g - 18 * b + 128) >> 8) + 128;
                uv_plane[uv_row + dx] = u.clamp(0, 255) as u8;
                uv_plane[uv_row + dx + 1] = v.clamp(0, 255) as u8;
            }
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn nv12_to_bgra_cpu(
    nv12: &[u8],
    tex_w: u32,
    tex_h: u32,
    crop_x: i32,
    crop_y: i32,
    crop_w: i32,
    crop_h: i32,
    dst_w: u32,
    dst_h: u32,
) -> Vec<u8> {
    let tw = tex_w as usize;
    let th = tex_h as usize;
    let cw = crop_w.max(1) as usize;
    let ch = crop_h.max(1) as usize;
    let dw = dst_w.max(1) as usize;
    let dh = dst_h.max(1) as usize;
    let cx0 = crop_x.max(0) as usize;
    let cy0 = crop_y.max(0) as usize;
    let uv_base = tw * th;
    let mut out = vec![0u8; dw * dh * 4];
    for dy in 0..dh {
        let sy = (cy0 + (dy * ch) / dh).min(th.saturating_sub(1));
        let uv_row = uv_base + (sy / 2) * tw;
        for dx in 0..dw {
            let sx = (cx0 + (dx * cw) / dw).min(tw.saturating_sub(1));
            let y_val = i32::from(*nv12.get(sy * tw + sx).unwrap_or(&16)) - 16;
            let uv_idx = uv_row + (sx & !1);
            let u_val = i32::from(*nv12.get(uv_idx).unwrap_or(&128)) - 128;
            let v_val = i32::from(*nv12.get(uv_idx + 1).unwrap_or(&128)) - 128;
            let c = 298 * y_val;
            let r = (c + 409 * v_val + 128) >> 8;
            let g = (c - 100 * u_val - 208 * v_val + 128) >> 8;
            let b = (c + 516 * u_val + 128) >> 8;
            let o = (dy * dw + dx) * 4;
            out[o] = b.clamp(0, 255) as u8;
            out[o + 1] = g.clamp(0, 255) as u8;
            out[o + 2] = r.clamp(0, 255) as u8;
            out[o + 3] = 255;
        }
    }
    out
}

impl VideoCodec {
    const fn subtype(self) -> GUID {
        match self {
            Self::H264 => MFVideoFormat_H264,
            Self::Hevc => MFVideoFormat_HEVC,
        }
    }

    const fn profile(self) -> u32 {
        match self {
            Self::H264 => eAVEncH264VProfile_Main.0 as u32,
            Self::Hevc => eAVEncH265VProfile_Main_420_8.0 as u32,
        }
    }
}

fn friendly_name_from_activate(act: &IMFActivate) -> String {
    let mut pwstr = PWSTR::null();
    let mut len = 0u32;
    // SAFETY: Queries `MFT_FRIENDLY_NAME_Attribute` string from `IMFActivate` and frees via `CoTaskMemFree`.
    unsafe {
        if act
            .GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &raw mut pwstr, &raw mut len)
            .is_ok()
            && !pwstr.is_null()
        {
            let name = pwstr.to_string().unwrap_or_default();
            CoTaskMemFree(Some(pwstr.0.cast()));
            if !name.trim().is_empty() {
                return name;
            }
        }
    }
    "Media Foundation".into()
}

/// Where to look for an encoder.
#[derive(Copy, Clone, Debug, Eq, Hash, PartialEq)]
enum EncoderPlace {
    /// The graphics card that captures the screen.
    ThisCard,
    /// Any of them. Windows wakes a sleeping graphics card for that, which takes seconds.
    AnyCard,
    Processor,
}

impl EncoderPlace {
    /// In the order they are tried.
    const fn for_codec(codec: VideoCodec, hardware: bool) -> &'static [Self] {
        match (codec, hardware) {
            (VideoCodec::H264, true) => &[Self::ThisCard, Self::AnyCard, Self::Processor],
            (VideoCodec::H264, false) => &[Self::Processor],
            // In software HEVC takes too much of the processor.
            (VideoCodec::Hevc, true) => &[Self::ThisCard],
            (VideoCodec::Hevc, false) => &[],
        }
    }
}

/// Names the graphics card that `create_d3d11_device` uses to `MFTEnum2`.
fn this_card() -> windows::core::Result<IMFAttributes> {
    let mut attributes = None;
    // SAFETY: Reads the first adapter and stores its id as the bytes `MFTEnum2` asks for.
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
        let luid = factory.EnumAdapters1(0)?.GetDesc1()?.AdapterLuid;
        MFCreateAttributes(&raw mut attributes, 1)?;
        let attributes: IMFAttributes = attributes.ok_or_else(windows::core::Error::empty)?;
        let mut id = [0; 8];
        id[..4].copy_from_slice(&luid.LowPart.to_ne_bytes());
        id[4..].copy_from_slice(&luid.HighPart.to_ne_bytes());
        attributes.SetBlob(&MFT_ENUM_ADAPTER_LUID, &id)?;
        Ok(attributes)
    }
}

/// What Windows knows about the encoders it found, enough to open them as often as needed.
type KnownEncoders = HashMap<(VideoCodec, EncoderPlace), Vec<Vec<u8>>>;
static KNOWN_ENCODERS: Mutex<Option<KnownEncoders>> = Mutex::new(None);

/// The encoders of `place`, best first.
fn encoders(codec: VideoCodec, place: EncoderPlace) -> Vec<IMFActivate> {
    if place == EncoderPlace::Processor {
        return enum_encoders(codec, place);
    }
    // Looking for them wakes every graphics card, which takes seconds on a laptop with two.
    let mut known = KNOWN_ENCODERS.lock().unwrap_or_else(|e| e.into_inner());
    let known = known.get_or_insert_default();
    if let Some(descriptions) = known.get(&(codec, place)) {
        return descriptions
            .iter()
            .filter_map(|d| activate(d).ok())
            .collect();
    }
    let found = enum_encoders(codec, place);
    if !found.is_empty() {
        let descriptions = found.iter().filter_map(|e| describe(e).ok()).collect();
        known.insert((codec, place), descriptions);
    }
    found
}

/// Looks again next time, since a new driver may have replaced them.
fn forget_encoders() {
    *KNOWN_ENCODERS.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

fn describe(encoder: &IMFActivate) -> windows::core::Result<Vec<u8>> {
    // SAFETY: The buffer has the size Windows asks for.
    unsafe {
        let mut description = vec![0; MFGetAttributesAsBlobSize(encoder)? as usize];
        MFGetAttributesAsBlob(encoder, &mut description)?;
        Ok(description)
    }
}

fn activate(description: &[u8]) -> windows::core::Result<IMFActivate> {
    // SAFETY: Fills a new object from what `describe` returned.
    unsafe {
        let encoder = MFCreateTransformActivate()?;
        MFInitAttributesFromBlob(&encoder, description)?;
        Ok(encoder)
    }
}

fn enum_encoders(codec: VideoCodec, place: EncoderPlace) -> Vec<IMFActivate> {
    let card = match place {
        EncoderPlace::ThisCard => match this_card() {
            Ok(card) => Some(card),
            Err(_) => return Vec::new(),
        },
        EncoderPlace::AnyCard | EncoderPlace::Processor => None,
    };
    let flags = if place == EncoderPlace::Processor {
        MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER
    } else {
        MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_ASYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER
    };
    let out_info = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: codec.subtype(),
    };
    let mut results = Vec::new();
    let mut ptr: *mut Option<IMFActivate> = null_mut();
    let mut count = 0u32;
    // SAFETY: Standard Media Foundation activation enumeration. `count` contiguous slots are owned
    // until `CoTaskMemFree`.
    unsafe {
        let found = MFTEnum2(
            MFT_CATEGORY_VIDEO_ENCODER,
            flags,
            None,
            Some(&raw const out_info),
            card.as_ref(),
            &raw mut ptr,
            &raw mut count,
        );
        if found.is_ok() && !ptr.is_null() {
            let slice = std::slice::from_raw_parts_mut(ptr, count as usize);
            results.extend(slice.iter_mut().filter_map(Option::take));
            CoTaskMemFree(Some(ptr.cast()));
        }
    }
    results
}

/// Probes available H.264 Media Foundation encoders cleanly without spinning up capture/GPU state.
pub fn probe_local_stream_capabilities() -> StreamCapabilities {
    let _mf = MfGuard::startup();
    let first = EncoderPlace::for_codec(VideoCodec::H264, true)
        .iter()
        .find_map(|place| {
            Some((
                *place,
                encoders(VideoCodec::H264, *place).into_iter().next()?,
            ))
        });
    if let Some((place, first)) = first {
        let name = friendly_name_from_activate(&first);
        let is_hw = place != EncoderPlace::Processor;
        let summary = if !encoders(VideoCodec::Hevc, EncoderPlace::ThisCard).is_empty() {
            format!("Hardware H.264 and HEVC ready ({name})")
        } else if is_hw {
            format!("Hardware H.264 ready ({name})")
        } else {
            format!("Software H.264 ready ({name})")
        };
        StreamCapabilities {
            supported: true,
            hw_encoder: is_hw,
            encoder_name: name,
            summary,
        }
    } else {
        StreamCapabilities {
            supported: false,
            hw_encoder: false,
            encoder_name: "None".into(),
            summary: "No Windows Media Foundation H.264 encoder found".into(),
        }
    }
}

/// Set when a picture could not be decoded although the graphics card said it can.
static HEVC_FAILED: AtomicBool = AtomicBool::new(false);

/// Whether the graphics card of this PC shows HEVC video. Takes a moment the first time.
pub fn decodes_hevc() -> bool {
    static READY: OnceLock<bool> = OnceLock::new();
    !HEVC_FAILED.load(Ordering::Relaxed)
        && *READY.get_or_init(|| find_hevc_decoder().unwrap_or(false))
}

pub(crate) fn hevc_failed() {
    HEVC_FAILED.store(true, Ordering::Relaxed);
}

#[cfg(test)]
pub(crate) fn hevc_works_again() {
    HEVC_FAILED.store(false, Ordering::Relaxed);
}

fn find_hevc_decoder() -> Result<bool, String> {
    let (device, _) = crate::win_capture::create_d3d11_device()?;
    let video: ID3D11VideoDevice = device.cast().map_err(|e| e.to_string())?;
    // SAFETY: Asks a valid device about a format.
    let can = unsafe {
        video.CheckVideoDecoderFormat(&D3D11_DECODER_PROFILE_HEVC_VLD_MAIN, DXGI_FORMAT_NV12)
    };
    if !can.is_ok_and(|can| can.as_bool()) {
        return Ok(false);
    }
    // Windows may lack the HEVC extension.
    let manager = create_dxgi_device_manager(&device)?;
    let decoder = MfVideoDecoder::new(VideoCodec::Hevc, 1280, 720, Some(&manager))?;
    Ok(decoder.on_gpu())
}

/// After this many frames in a row that came out late, the encoder is not waited for any more.
const MOST_LATE_OUTPUTS: u32 = 8;

fn bitrate_bps(kbps: u32) -> u32 {
    kbps.saturating_mul(1000).max(500_000)
}

/// Media Foundation low-latency encoder wrapping both Hardware Async MFTs and Sync SW MFT.
pub struct MfVideoEncoder {
    _mf: MfGuard,
    codec: VideoCodec,
    transform: IMFTransform,
    event_gen: Option<IMFMediaEventGenerator>,
    codec_api: Option<ICodecAPI>,
    is_hardware: bool,
    encoder_name: String,
    uses_d3d_samples: bool,
    width: u32,
    height: u32,
    fps: u32,
    frame_duration_hns: i64,
    need_input_credits: usize,
    /// Frames that went in and are not out yet.
    in_encoder: usize,
    /// Frames in a row that were not out in time.
    late_outputs: u32,
    cached_headers: Option<Vec<u8>>,
    out_buf_size: u32,
    out_provides_samples: bool,
}

// SAFETY: Media Foundation objects may be used from any thread of the multithreaded apartment, which
// `ensure_winrt_mta` keeps for the whole process. Only one thread at a time has the encoder.
unsafe impl Send for MfVideoEncoder {}

impl MfVideoEncoder {
    pub fn new(
        codec: VideoCodec,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_kbps: u32,
        d3d_manager: Option<&IMFDXGIDeviceManager>,
        allow_hardware: bool,
    ) -> Result<Self, String> {
        crate::win_capture::ensure_winrt_mta();
        let mf = MfGuard::startup()?;
        let candidates = EncoderPlace::for_codec(codec, allow_hardware)
            .iter()
            .flat_map(|place| {
                let is_hw = *place != EncoderPlace::Processor;
                encoders(codec, *place).into_iter().map(move |a| (is_hw, a))
            });
        let mut last_err = format!("no {} encoder candidates found", codec.name());

        for (is_hw, activate) in candidates {
            let name = friendly_name_from_activate(&activate);
            match Self::init_one(
                &activate,
                is_hw,
                name.clone(),
                codec,
                width,
                height,
                fps,
                bitrate_kbps,
                d3d_manager,
            ) {
                Ok(mut enc) => {
                    enc._mf = mf;
                    return Ok(enc);
                }
                Err(err) => {
                    tracing::debug!(encoder = %name, %err, "encoder candidate skipped");
                    if is_hw {
                        forget_encoders();
                    }
                    last_err = format!("{name}: {err}");
                }
            }
        }
        Err(last_err)
    }

    #[allow(clippy::too_many_arguments)]
    fn init_one(
        activate: &IMFActivate,
        is_hardware: bool,
        encoder_name: String,
        codec: VideoCodec,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_kbps: u32,
        d3d_manager: Option<&IMFDXGIDeviceManager>,
    ) -> Result<Self, String> {
        // SAFETY: Activates MFT COM object cleanly.
        let transform: IMFTransform =
            unsafe { activate.ActivateObject() }.map_err(|e| format!("ActivateObject: {e}"))?;

        let attrs = unsafe { transform.GetAttributes() }.ok();
        let mut is_async = false;
        let mut d3d_aware = false;
        if let Some(ref a) = attrs {
            let _ = unsafe { a.SetUINT32(&MF_LOW_LATENCY, 1) };
            if unsafe { a.GetUINT32(&MF_TRANSFORM_ASYNC) }.unwrap_or(0) != 0 {
                let _ = unsafe { a.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1) };
                is_async = true;
            }
            d3d_aware = unsafe { a.GetUINT32(&MF_SA_D3D11_AWARE) }.unwrap_or(0) != 0;
        }

        let bitrate_bps = bitrate_bps(bitrate_kbps);
        let codec_api = transform.cast::<ICodecAPI>().ok();
        if let Some(ref api) = codec_api {
            let v_low = variant_bool(true);
            let v_rc = variant_u32(eAVEncCommonRateControlMode_CBR.0 as u32);
            let v_br = variant_u32(bitrate_bps);
            let v_b = variant_u32(0);
            // The connection loses nothing, so a picture never has to be sent whole again just in
            // case. The viewer asks for one when it needs it.
            let v_gop = variant_u32(fps.saturating_mul(600));
            // SAFETY: Low-latency & B-frame count must be set BEFORE media types on MF MFTs.
            unsafe {
                let _ = api.SetValue(&CODECAPI_AVLowLatencyMode, &raw const v_low);
                let _ = api.SetValue(&CODECAPI_AVEncCommonRateControlMode, &raw const v_rc);
                let _ = api.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &raw const v_br);
                let _ = api.SetValue(&CODECAPI_AVEncMPVDefaultBPictureCount, &raw const v_b);
                let _ = api.SetValue(&CODECAPI_AVEncMPVGOPSize, &raw const v_gop);
            }
        }

        let event_gen = if is_async {
            transform.cast::<IMFMediaEventGenerator>().ok()
        } else {
            None
        };

        let mut uses_d3d_samples = false;
        if d3d_aware && let Some(mgr) = d3d_manager {
            let mgr_ptr = mgr.as_raw() as usize;
            if unsafe { transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, mgr_ptr) }.is_ok() {
                uses_d3d_samples = true;
            }
        }

        // SAFETY: Allocates MF media types cleanly.
        let out_type: IMFMediaType =
            unsafe { MFCreateMediaType() }.map_err(|e| format!("MFCreateMediaType out: {e}"))?;
        unsafe {
            out_type
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .and_then(|_| out_type.SetGUID(&MF_MT_SUBTYPE, &codec.subtype()))
                .and_then(|_| out_type.SetUINT32(&MF_MT_AVG_BITRATE, bitrate_bps))
                .and_then(|_| out_type.SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(width, height)))
                .and_then(|_| out_type.SetUINT64(&MF_MT_FRAME_RATE, pack_u64(fps, 1)))
                .and_then(|_| {
                    out_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
                })
                .and_then(|_| out_type.SetUINT32(&MF_MT_MPEG2_PROFILE, codec.profile()))
        }
        .map_err(|e| format!("configure output media type: {e}"))?;

        unsafe { transform.SetOutputType(0, &out_type, 0) }
            .map_err(|e| format!("SetOutputType: {e}"))?;

        let in_type: IMFMediaType =
            unsafe { MFCreateMediaType() }.map_err(|e| format!("MFCreateMediaType in: {e}"))?;
        unsafe {
            in_type
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .and_then(|_| in_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12))
                .and_then(|_| in_type.SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(width, height)))
                .and_then(|_| in_type.SetUINT64(&MF_MT_FRAME_RATE, pack_u64(fps, 1)))
                .and_then(|_| {
                    in_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
                })
        }
        .map_err(|e| format!("configure NV12 input media type: {e}"))?;

        unsafe { transform.SetInputType(0, &in_type, 0) }
            .map_err(|e| format!("SetInputType(NV12): {e}"))?;

        let stream_info = unsafe { transform.GetOutputStreamInfo(0) }
            .map_err(|e| format!("GetOutputStreamInfo: {e}"))?;
        let out_provides_samples = (stream_info.dwFlags & 0x300) != 0;

        unsafe {
            transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .map_err(|e| format!("NOTIFY_BEGIN_STREAMING: {e}"))?;
            transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .map_err(|e| format!("NOTIFY_START_OF_STREAM: {e}"))?;
        }

        Ok(Self {
            _mf: MfGuard(false),
            codec,
            transform,
            event_gen,
            codec_api,
            is_hardware,
            encoder_name,
            uses_d3d_samples,
            width,
            height,
            fps: fps.max(1),
            frame_duration_hns: 10_000_000 / i64::from(fps.max(1)),
            need_input_credits: 0,
            in_encoder: 0,
            late_outputs: 0,
            cached_headers: None,
            out_buf_size: stream_info.cbSize.max(512 * 1024),
            out_provides_samples,
        })
    }

    pub fn is_hardware(&self) -> bool {
        self.is_hardware
    }

    pub fn codec(&self) -> VideoCodec {
        self.codec
    }

    pub fn encoder_name(&self) -> &str {
        &self.encoder_name
    }

    pub fn uses_d3d_samples(&self) -> bool {
        self.uses_d3d_samples
    }

    pub fn force_keyframe(&self) {
        if let Some(ref api) = self.codec_api {
            let v = variant_u32(1);
            // SAFETY: Triggers immediate IDR on next encoded frame.
            unsafe {
                let _ = api.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &raw const v);
            }
        }
    }

    /// Changes the bitrate from the next frame on.
    pub fn set_bitrate(&self, kbps: u32) {
        if let Some(ref api) = self.codec_api {
            let v = variant_u32(bitrate_bps(kbps));
            // SAFETY: Sets an integer property of the encoder.
            if let Err(err) =
                unsafe { api.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &raw const v) }
            {
                tracing::debug!(%err, encoder = %self.encoder_name, "bitrate not changed");
            }
        }
    }

    /// Encodes one frame (`nv12_tex` when `uses_d3d_samples`, else `nv12_cpu` bytes) and returns
    /// any ready Annex-B access units plus `is_keyframe`.
    pub fn encode(
        &mut self,
        nv12_tex: Option<&ID3D11Texture2D>,
        nv12_cpu: Option<&[u8]>,
        pts_hns: i64,
    ) -> Result<Vec<(Vec<u8>, bool)>, String> {
        let sample = self.build_input_sample(nv12_tex, nv12_cpu, pts_hns)?;
        let mut produced = Vec::new();

        if let Some(ev_gen) = self.event_gen.clone() {
            while self.need_input_credits == 0 {
                // SAFETY: Polls async MFT events until input slot is requested or output is ready.
                let ev = unsafe { ev_gen.GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0)) }
                    .map_err(|e| format!("Async MFT GetEvent: {e}"))?;
                let ty =
                    unsafe { ev.GetType() }.map_err(|e| format!("IMFMediaEvent::GetType: {e}"))?;
                if ty == METransformNeedInput.0 as u32 {
                    self.need_input_credits += 1;
                } else if ty == METransformHaveOutput.0 as u32
                    && let Some(au) = self.pull_one_output()?
                {
                    produced.push(au);
                }
            }
            self.need_input_credits -= 1;
            // SAFETY: Submits input sample in response to `METransformNeedInput`.
            unsafe { self.transform.ProcessInput(0, &sample, 0) }
                .map_err(|e| format!("Async MFT ProcessInput: {e}"))?;

            // Some encoders ask for the next frame before this one is out. Without waiting for it,
            // the last change on the screen would only be sent together with the next one. Encoders
            // that always keep a frame are not waited for.
            let expected = self.in_encoder + 1;
            let patience = if self.late_outputs < MOST_LATE_OUTPUTS {
                Duration::from_secs(1) / self.fps.max(1)
            } else {
                Duration::ZERO
            };
            let give_up = Instant::now() + patience;
            loop {
                match unsafe { ev_gen.GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(1)) } {
                    Ok(ev) => {
                        let ty = unsafe { ev.GetType() }.unwrap_or(0);
                        if ty == METransformNeedInput.0 as u32 {
                            self.need_input_credits += 1;
                        } else if ty == METransformHaveOutput.0 as u32
                            && let Some(au) = self.pull_one_output()?
                        {
                            produced.push(au);
                        }
                    }
                    Err(_) if produced.len() < expected && Instant::now() < give_up => {
                        std::thread::sleep(Duration::from_micros(500));
                    }
                    Err(_) => break,
                }
            }
            self.in_encoder = expected.saturating_sub(produced.len());
            if self.in_encoder == 0 {
                self.late_outputs = 0;
            } else {
                self.late_outputs = self.late_outputs.saturating_add(1);
            }
            return Ok(produced);
        }

        // Synchronous MFT path
        // SAFETY: Submits input sample cleanly.
        unsafe { self.transform.ProcessInput(0, &sample, 0) }
            .map_err(|e| format!("Sync MFT ProcessInput: {e}"))?;
        while let Some(au) = self.pull_one_output()? {
            produced.push(au);
        }
        Ok(produced)
    }

    fn build_input_sample(
        &self,
        nv12_tex: Option<&ID3D11Texture2D>,
        nv12_cpu: Option<&[u8]>,
        pts_hns: i64,
    ) -> Result<IMFSample, String> {
        let sample: IMFSample =
            unsafe { MFCreateSample() }.map_err(|e| format!("MFCreateSample: {e}"))?;
        let buffer: IMFMediaBuffer = if self.uses_d3d_samples
            && let Some(tex) = nv12_tex
        {
            unsafe { MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, tex, 0, false) }
                .map_err(|e| format!("MFCreateDXGISurfaceBuffer: {e}"))?
        } else {
            let bytes = nv12_cpu.ok_or_else(|| "missing CPU NV12 bytes for encoder".to_string())?;
            let mem = unsafe { MFCreateMemoryBuffer(bytes.len() as u32) }
                .map_err(|e| format!("MFCreateMemoryBuffer: {e}"))?;
            let mut ptr = null_mut();
            let mut max_len = 0u32;
            // SAFETY: Locks buffer, copies NV12 pixels, sets current length, unlocks.
            unsafe {
                mem.Lock(&raw mut ptr, Some(&raw mut max_len), None)
                    .map_err(|e| format!("IMFMediaBuffer::Lock: {e}"))?;
                let copy_len = bytes.len().min(max_len as usize);
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, copy_len);
                mem.Unlock()
                    .map_err(|e| format!("IMFMediaBuffer::Unlock: {e}"))?;
                mem.SetCurrentLength(copy_len as u32)
                    .map_err(|e| format!("SetCurrentLength: {e}"))?;
            }
            mem
        };

        // SAFETY: Attaches buffer and frame timing metadata.
        unsafe {
            sample
                .AddBuffer(&buffer)
                .map_err(|e| format!("AddBuffer: {e}"))?;
            let _ = sample.SetSampleTime(pts_hns);
            let _ = sample.SetSampleDuration(self.frame_duration_hns);
        }
        let _ = (self.width, self.height);
        Ok(sample)
    }

    fn pull_one_output(&mut self) -> Result<Option<(Vec<u8>, bool)>, String> {
        let alloc_sample = if !self.out_provides_samples {
            let s = unsafe { MFCreateSample() }.map_err(|e| format!("MFCreateSample out: {e}"))?;
            let b = unsafe { MFCreateMemoryBuffer(self.out_buf_size) }
                .map_err(|e| format!("MFCreateMemoryBuffer out: {e}"))?;
            unsafe { s.AddBuffer(&b) }.map_err(|e| format!("AddBuffer out: {e}"))?;
            Some(s)
        } else {
            None
        };

        let mut out_data = [MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: 0,
            pSample: std::mem::ManuallyDrop::new(alloc_sample),
            dwStatus: 0,
            pEvents: std::mem::ManuallyDrop::new(None),
        }];
        let mut status = 0u32;
        // SAFETY: `ProcessOutput` populates `out_data[0].pSample`.
        let res = unsafe {
            self.transform
                .ProcessOutput(0, &mut out_data, &raw mut status)
        };
        let taken_sample = unsafe { std::mem::ManuallyDrop::take(&mut out_data[0].pSample) };
        let _events = unsafe { std::mem::ManuallyDrop::take(&mut out_data[0].pEvents) };

        match res {
            Ok(()) => {}
            Err(err) if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(None),
            Err(err) => return Err(format!("ProcessOutput(enc): {err}")),
        }

        let Some(sample) = taken_sample else {
            return Ok(None);
        };
        let buf = unsafe { sample.ConvertToContiguousBuffer() }
            .map_err(|e| format!("ConvertToContiguousBuffer: {e}"))?;
        let mut ptr = null_mut();
        let mut cur_len = 0u32;
        // SAFETY: Reads encoded Annex-B bytes cleanly.
        let raw_au = unsafe {
            buf.Lock(&raw mut ptr, None, Some(&raw mut cur_len))
                .map_err(|e| format!("Lock output buffer: {e}"))?;
            let slice = std::slice::from_raw_parts(ptr, cur_len as usize).to_vec();
            let _ = buf.Unlock();
            slice
        };
        if raw_au.is_empty() {
            return Ok(None);
        }

        let mut packet = self.codec.read_packet(&raw_au);
        if packet.headers.is_some() {
            self.cached_headers = packet.headers;
        } else if packet.keyframe
            && let Some(headers) = &self.cached_headers
        {
            packet.data.splice(..0, headers.iter().copied());
        }
        Ok(Some((packet.data, packet.keyframe)))
    }
}

/// Decoded NV12 video frame ready for GPU or CPU blitting onto the viewer SwapChain.
pub enum DecodedVideoFrame {
    GpuTexture {
        texture: ID3D11Texture2D,
        subresource: u32,
        tex_width: u32,
        tex_height: u32,
        crop: (i32, i32, i32, i32),
    },
    CpuNv12 {
        width: u32,
        height: u32,
        crop: (i32, i32, i32, i32),
        data: Vec<u8>,
    },
}

/// Low-latency Microsoft Media Foundation Video Decoder (`NV12` / DXVA GPU acceleration).
pub struct MfVideoDecoder {
    _mf: MfGuard,
    codec: VideoCodec,
    transform: IMFTransform,
    uses_d3d_output: bool,
    width: u32,
    height: u32,
    crop: (i32, i32, i32, i32),
    out_buf_size: u32,
    out_provides_samples: bool,
    pending_frames: VecDeque<DecodedVideoFrame>,
}

impl MfVideoDecoder {
    pub fn new(
        codec: VideoCodec,
        width: u32,
        height: u32,
        d3d_manager: Option<&IMFDXGIDeviceManager>,
    ) -> Result<Self, String> {
        let mf = MfGuard::startup()?;
        let in_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: codec.subtype(),
        };
        let mut ptr: *mut Option<IMFActivate> = null_mut();
        let mut count = 0u32;
        // SAFETY: Enumerates registered decoder MFTs (sync Microsoft decoder preferred).
        unsafe {
            MFTEnumEx(
                MFT_CATEGORY_VIDEO_DECODER,
                MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER,
                Some(&raw const in_info),
                None,
                &raw mut ptr,
                &raw mut count,
            )
        }
        .map_err(|e| format!("MFTEnumEx(decoder): {e}"))?;

        let mut acts = Vec::new();
        if !ptr.is_null() {
            // SAFETY: Takes ownership of `count` elements cleanly.
            unsafe {
                let slice = std::slice::from_raw_parts_mut(ptr, count as usize);
                for slot in slice {
                    if let Some(a) = slot.take() {
                        acts.push(a);
                    }
                }
                CoTaskMemFree(Some(ptr.cast()));
            }
        }

        let activate = acts
            .into_iter()
            .next()
            .ok_or_else(|| format!("no Media Foundation {} decoder found", codec.name()))?;
        let transform: IMFTransform =
            unsafe { activate.ActivateObject() }.map_err(|e| format!("Activate dec: {e}"))?;

        let mut uses_d3d_output = false;
        if let Ok(attrs) = unsafe { transform.GetAttributes() } {
            let _ = unsafe { attrs.SetUINT32(&MF_LOW_LATENCY, 1) };
            let d3d_aware = unsafe { attrs.GetUINT32(&MF_SA_D3D11_AWARE) }.unwrap_or(0) != 0;
            if d3d_aware
                && let Some(mgr) = d3d_manager
                && unsafe {
                    transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, mgr.as_raw() as usize)
                }
                .is_ok()
            {
                uses_d3d_output = true;
            }
        }
        if let Ok(api) = transform.cast::<ICodecAPI>() {
            let v_low = variant_bool(true);
            // SAFETY: Enables zero-frame-reorder low-latency decoding.
            unsafe {
                let _ = api.SetValue(&CODECAPI_AVLowLatencyMode, &raw const v_low);
            }
        }

        let in_type: IMFMediaType =
            unsafe { MFCreateMediaType() }.map_err(|e| format!("MFCreateMediaType dec in: {e}"))?;
        unsafe {
            in_type
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .and_then(|_| in_type.SetGUID(&MF_MT_SUBTYPE, &codec.subtype()))
                .and_then(|_| in_type.SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(width, height)))
                .and_then(|_| {
                    in_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
                })
        }
        .map_err(|e| format!("configure decoder input type: {e}"))?;
        unsafe { transform.SetInputType(0, &in_type, 0) }
            .map_err(|e| format!("decoder SetInputType: {e}"))?;

        let mut dec = Self {
            _mf: mf,
            codec,
            transform,
            uses_d3d_output,
            width,
            height,
            crop: (0, 0, width as i32, height as i32),
            out_buf_size: width
                .saturating_mul(height)
                .saturating_mul(2)
                .max(256 * 1024),
            out_provides_samples: uses_d3d_output,
            pending_frames: VecDeque::new(),
        };
        dec.select_nv12_output_type()?;
        unsafe {
            dec.transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .map_err(|e| format!("dec BEGIN_STREAMING: {e}"))?;
            dec.transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .map_err(|e| format!("dec START_OF_STREAM: {e}"))?;
        }
        Ok(dec)
    }

    pub fn codec(&self) -> VideoCodec {
        self.codec
    }

    pub fn on_gpu(&self) -> bool {
        self.uses_d3d_output
    }

    fn select_nv12_output_type(&mut self) -> Result<(), String> {
        for idx in 0..32u32 {
            let Ok(avail) = (unsafe { self.transform.GetOutputAvailableType(0, idx) }) else {
                break;
            };
            if unsafe { avail.GetGUID(&MF_MT_SUBTYPE) }.ok() == Some(MFVideoFormat_NV12) {
                unsafe { self.transform.SetOutputType(0, &avail, 0) }
                    .map_err(|e| format!("decoder SetOutputType(NV12): {e}"))?;
                self.refresh_output_geometry(&avail);
                let info = unsafe { self.transform.GetOutputStreamInfo(0) }
                    .map_err(|e| format!("dec GetOutputStreamInfo: {e}"))?;
                self.out_provides_samples = self.uses_d3d_output || ((info.dwFlags & 0x300) != 0);
                self.out_buf_size = info
                    .cbSize
                    .max(self.width.saturating_mul(self.height).saturating_mul(2));
                return Ok(());
            }
        }
        Err("the decoder did not offer NV12 output".into())
    }

    fn refresh_output_geometry(&mut self, mt: &IMFMediaType) {
        if let Ok(packed) = unsafe { mt.GetUINT64(&MF_MT_FRAME_SIZE) } {
            let (w, h) = unpack_u64(packed);
            if w > 0 && h > 0 {
                self.width = w;
                self.height = h;
                self.crop = (0, 0, w as i32, h as i32);
            }
        }
        let mut area = MFVideoArea::default();
        let mut copied = 0u32;
        let blob_slice = unsafe {
            std::slice::from_raw_parts_mut(
                (&raw mut area).cast::<u8>(),
                std::mem::size_of::<MFVideoArea>(),
            )
        };
        if unsafe {
            mt.GetBlob(
                &MF_MT_MINIMUM_DISPLAY_APERTURE,
                blob_slice,
                Some(&raw mut copied),
            )
        }
        .is_ok()
            && area.Area.cx > 0
            && area.Area.cy > 0
        {
            self.crop = (
                i32::from(area.OffsetX.value),
                i32::from(area.OffsetY.value),
                area.Area.cx,
                area.Area.cy,
            );
        }
    }

    pub fn flush(&mut self) {
        self.pending_frames.clear();
        // SAFETY: Flushes decoder DPB on clean stream seek/resync.
        unsafe {
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
        }
    }

    pub fn decode(
        &mut self,
        annex_b: &[u8],
        pts_hns: i64,
    ) -> Result<Vec<DecodedVideoFrame>, String> {
        let sample: IMFSample =
            unsafe { MFCreateSample() }.map_err(|e| format!("MFCreateSample dec: {e}"))?;
        let buf: IMFMediaBuffer = unsafe { MFCreateMemoryBuffer(annex_b.len() as u32) }
            .map_err(|e| format!("MFCreateMemoryBuffer dec: {e}"))?;
        let mut ptr = null_mut();
        // SAFETY: Copies Annex-B payload cleanly into MF input buffer.
        unsafe {
            buf.Lock(&raw mut ptr, None, None)
                .map_err(|e| format!("dec Lock: {e}"))?;
            std::ptr::copy_nonoverlapping(annex_b.as_ptr(), ptr, annex_b.len());
            buf.Unlock().map_err(|e| format!("dec Unlock: {e}"))?;
            buf.SetCurrentLength(annex_b.len() as u32)
                .map_err(|e| format!("dec SetCurrentLength: {e}"))?;
            sample
                .AddBuffer(&buf)
                .map_err(|e| format!("dec AddBuffer: {e}"))?;
            let _ = sample.SetSampleTime(pts_hns);
        }

        unsafe { self.transform.ProcessInput(0, &sample, 0) }
            .map_err(|e| format!("dec ProcessInput: {e}"))?;

        let mut out = Vec::new();
        loop {
            let alloc_sample = if !self.out_provides_samples {
                let s = unsafe { MFCreateSample() }.map_err(|e| format!("dec out sample: {e}"))?;
                let b = unsafe { MFCreateMemoryBuffer(self.out_buf_size) }
                    .map_err(|e| format!("dec out buf: {e}"))?;
                unsafe { s.AddBuffer(&b) }.map_err(|e| format!("dec out AddBuffer: {e}"))?;
                Some(s)
            } else {
                None
            };
            let mut odb = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: std::mem::ManuallyDrop::new(alloc_sample),
                dwStatus: 0,
                pEvents: std::mem::ManuallyDrop::new(None),
            }];
            let mut status = 0u32;
            let res = unsafe { self.transform.ProcessOutput(0, &mut odb, &raw mut status) };
            let taken_sample = unsafe { std::mem::ManuallyDrop::take(&mut odb[0].pSample) };
            let _events = unsafe { std::mem::ManuallyDrop::take(&mut odb[0].pEvents) };

            match res {
                Ok(()) => {
                    if let Some(s) = taken_sample
                        && let Some(frame) = self.extract_decoded_frame(&s)?
                    {
                        out.push(frame);
                    }
                }
                Err(err) if err.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    self.select_nv12_output_type()?;
                }
                Err(err) if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => break,
                Err(err) => return Err(format!("dec ProcessOutput: {err}")),
            }
        }
        Ok(out)
    }

    fn extract_decoded_frame(
        &self,
        sample: &IMFSample,
    ) -> Result<Option<DecodedVideoFrame>, String> {
        let buf = unsafe { sample.GetBufferByIndex(0) }
            .map_err(|e| format!("dec GetBufferByIndex(0): {e}"))?;
        if self.uses_d3d_output
            && let Ok(dxgi_buf) = buf.cast::<IMFDXGIBuffer>()
        {
            let mut tex_ptr: *mut std::ffi::c_void = null_mut();
            if unsafe { dxgi_buf.GetResource(&ID3D11Texture2D::IID, &raw mut tex_ptr) }.is_ok()
                && !tex_ptr.is_null()
            {
                // SAFETY: `GetResource` incremented refcount of the `ID3D11Texture2D` pointer.
                let tex = unsafe { ID3D11Texture2D::from_raw(tex_ptr) };
                let subresource = unsafe { dxgi_buf.GetSubresourceIndex() }.unwrap_or(0);
                let mut desc = D3D11_TEXTURE2D_DESC::default();
                unsafe { tex.GetDesc(&raw mut desc) };
                return Ok(Some(DecodedVideoFrame::GpuTexture {
                    texture: tex,
                    subresource,
                    tex_width: desc.Width,
                    tex_height: desc.Height,
                    crop: self.crop,
                }));
            }
        }

        let contig = unsafe { sample.ConvertToContiguousBuffer() }
            .map_err(|e| format!("dec ConvertToContiguousBuffer: {e}"))?;
        let mut ptr = null_mut();
        let mut len = 0u32;
        // SAFETY: Copies CPU decoded NV12 frame cleanly.
        let bytes = unsafe {
            contig
                .Lock(&raw mut ptr, None, Some(&raw mut len))
                .map_err(|e| format!("dec Lock cpu buffer: {e}"))?;
            let data = std::slice::from_raw_parts(ptr, len as usize).to_vec();
            let _ = contig.Unlock();
            data
        };
        if bytes.is_empty() {
            return Ok(None);
        }
        Ok(Some(DecodedVideoFrame::CpuNv12 {
            width: self.width,
            height: self.height,
            crop: self.crop,
            data: bytes,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mf_h264_software_encode_decode_nv12_roundtrips() {
        let w = 256u32;
        let h = 144u32;
        let mut enc = MfVideoEncoder::new(VideoCodec::H264, w, h, 30, 1500, None, false)
            .expect("Microsoft Software H.264 encoder initializes");
        let mut dec = MfVideoDecoder::new(VideoCodec::H264, w, h, None)
            .expect("Microsoft H.264 decoder initializes");

        let mut nv12 = vec![0u8; (w * h * 3 / 2) as usize];
        for y in 0..h {
            for x in 0..w {
                nv12[(y * w + x) as usize] = ((x + y) % 220 + 16) as u8;
            }
        }
        for b in &mut nv12[(w * h) as usize..] {
            *b = 128;
        }

        let mut total_aus = 0usize;
        let mut total_decoded = 0usize;
        for frame_idx in 0..16i64 {
            let aus = enc
                .encode(None, Some(&nv12), frame_idx * 333_333)
                .expect("encode succeeds");
            total_aus += aus.len();
            for (au, _idr) in aus {
                let frames = dec
                    .decode(&au, frame_idx * 333_333)
                    .expect("decode succeeds");
                total_decoded += frames.len();
            }
        }
        assert!(
            total_aus > 0 && total_decoded > 0,
            "expected encoded/decoded frames from MF H.264 loopback (enc='{}', aus={total_aus}, decoded={total_decoded})",
            enc.encoder_name()
        );
    }

    /// Shows what each encoder of this PC does with the settings the stream depends on.
    #[test]
    #[ignore = "prints a report about the encoders of this PC"]
    fn encoder_report() {
        let _mf = MfGuard::startup().unwrap();
        let (w, h) = (1280u32, 720u32);
        let codec = match std::env::var("CODEC").as_deref() {
            Ok("hevc") => VideoCodec::Hevc,
            _ => VideoCodec::H264,
        };
        let everywhere = [EncoderPlace::AnyCard, EncoderPlace::Processor];
        for (is_hw, activate) in everywhere.into_iter().flat_map(|place| {
            let is_hw = place != EncoderPlace::Processor;
            enum_encoders(codec, place)
                .into_iter()
                .map(move |a| (is_hw, a))
        }) {
            let name = friendly_name_from_activate(&activate);
            let mut enc = match MfVideoEncoder::init_one(
                &activate,
                is_hw,
                name.clone(),
                codec,
                w,
                h,
                60,
                std::env::var("KBPS").map_or(12_000, |v| v.parse().unwrap()),
                None,
            ) {
                Ok(enc) => enc,
                Err(err) => {
                    eprintln!("{name}: {err}");
                    continue;
                }
            };
            let api = enc.codec_api.clone().unwrap();
            let mut noise = 1u32;
            let mut nv12 = vec![128u8; (w * h * 3 / 2) as usize];
            let (mut sizes, mut keys, mut lag) = (Vec::new(), Vec::new(), Vec::new());
            let started = std::time::Instant::now();
            for i in 0..360i64 {
                for (j, block) in nv12[..(w * h) as usize].chunks_mut(16).enumerate() {
                    if (j + i as usize).is_multiple_of(5) {
                        noise = noise.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                        block.fill((noise >> 24) as u8);
                    }
                }
                if i == 180 {
                    let v = variant_u32(3_000_000);
                    let _ = unsafe { api.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &raw const v) };
                    if std::env::var_os("KEY").is_some() {
                        enc.force_keyframe();
                    }
                }
                let outs = enc.encode(None, Some(&nv12), i * 166_667).unwrap();
                lag.push(outs.len());
                for (au, key) in outs {
                    sizes.push(au.len());
                    if key {
                        keys.push(i);
                    }
                }
            }
            let rate = |s: &[usize]| s.iter().sum::<usize>() * 8 * 60 / s.len().max(1) / 1000;
            let half = sizes.len() / 2;
            eprintln!(
                "{name}: out {} of 360, first {:?}, kbps {} then {} (last second {}), biggest {:?}, keys {keys:?}, {} ms",
                sizes.len(),
                &lag[..6],
                rate(&sizes[60..half]),
                rate(&sizes[half..]),
                rate(&sizes[sizes.len() - 60..]),
                sizes.iter().max(),
                started.elapsed().as_millis() / 360,
            );
        }
    }

    /// Scrolls through a picture and shows what is left of it after both codecs:
    /// `PNG=<file> cargo test -p kvm-stream --release -- --ignored --nocapture codecs_compared`
    #[test]
    #[ignore = "prints a comparison of the codecs of this PC"]
    fn codecs_compared() {
        let _mf = MfGuard::startup().unwrap();
        let file = std::env::var("PNG").expect("PNG=<file>");
        let mut reader =
            png::Decoder::new(std::io::BufReader::new(std::fs::File::open(file).unwrap()))
                .read_info()
                .unwrap();
        let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
        let info = reader.next_frame(&mut pixels).unwrap();
        let channels = info.color_type.samples();
        let (pw, ph) = (info.width as usize, info.height as usize);
        let (w, h) = (2560usize, 1440usize);
        let frame = |i: usize| {
            let mut bgra = vec![255u8; w * h * 4];
            for y in 0..h {
                for x in 0..w {
                    // Columns side by side that scroll at different speeds.
                    let (column, x_in) = (x / pw, x % pw);
                    let at = ((y + i * (4 + column * 7)) % ph * pw + x_in) * channels;
                    let to = (y * w + x) * 4;
                    for c in 0..3 {
                        bgra[to + c] = pixels[at + 2 - c];
                    }
                }
            }
            bgra_to_nv12_cpu(&bgra, w * 4, w as u32, h as u32, w as u32, h as u32)
        };
        let frames: Vec<Vec<u8>> = (0..60).map(frame).collect();
        for kbps in [3_000, 6_000, 12_000, 25_000] {
            for codec in [VideoCodec::H264, VideoCodec::Hevc] {
                let (w32, h32) = (w as u32, h as u32);
                let mut enc = match MfVideoEncoder::new(codec, w32, h32, 60, kbps, None, true) {
                    Ok(enc) => enc,
                    Err(err) => {
                        eprintln!("{}: {err}", codec.name());
                        continue;
                    }
                };
                let mut dec = MfVideoDecoder::new(codec, w32, h32, None).unwrap();
                let (mut bytes, mut shown, mut error, mut held) = (0usize, 0u64, 0f64, 0);
                let (mut enc_time, mut dec_time, mut late) = (Duration::ZERO, Duration::ZERO, 0);
                let start = Instant::now();
                const COUNT: usize = 240;
                for i in 0..COUNT {
                    let due = start + Duration::from_micros(16_667 * i as u64);
                    std::thread::sleep(due.saturating_duration_since(Instant::now()));
                    let source = &frames[i % frames.len()];
                    let begun = Instant::now();
                    let packets = enc.encode(None, Some(source), i as i64 * 166_667).unwrap();
                    enc_time += begun.elapsed();
                    late += usize::from(packets.is_empty());
                    for (packet, _) in packets {
                        bytes += packet.len();
                        let begun = Instant::now();
                        let decoded = dec.decode(&packet, i as i64 * 166_667).unwrap();
                        dec_time += begun.elapsed();
                        for picture in decoded {
                            let DecodedVideoFrame::CpuNv12 { width, data, .. } = picture else {
                                panic!("decoded on the GPU");
                            };
                            if i % 10 != 9 {
                                continue;
                            }
                            // Encoders and decoders may hold pictures back.
                            let squares = |source: &[u8]| -> f64 {
                                (0..h)
                                    .step_by(4)
                                    .flat_map(|y| (0..w).map(move |x| (y, x)))
                                    .map(|(y, x)| {
                                        let was = f64::from(source[y * w + x]);
                                        (was - f64::from(data[y * width as usize + x])).powi(2)
                                    })
                                    .sum()
                            };
                            let (behind, least) = (0..6)
                                .map(|n| (n, squares(&frames[(i - n) % frames.len()])))
                                .min_by(|a, b| a.1.total_cmp(&b.1))
                                .unwrap();
                            shown += 1;
                            held += behind;
                            error += least / (w * h / 4) as f64;
                        }
                    }
                }
                let psnr = 10.0 * (255.0f64.powi(2) / (error / shown.max(1) as f64)).log10();
                eprintln!(
                    "{:5} {kbps:6} kbps: got {:6}, PSNR {psnr:.1} dB, {:.1} pictures behind, encode {:.1} ms, decode {:.1} ms, {late} late, {}",
                    codec.name(),
                    bytes * 8 * 60 / COUNT / 1000,
                    held as f64 / shown.max(1) as f64,
                    enc_time.as_secs_f64() * 1000.0 / COUNT as f64,
                    dec_time.as_secs_f64() * 1000.0 / COUNT as f64,
                    enc.encoder_name(),
                );
            }
        }
    }

    /// Encoders work in blocks, so a window of any other size gets edges that must not show.
    #[test]
    #[ignore = "needs graphics cards that encode and decode HEVC"]
    fn any_window_size_keeps_its_edges() {
        let _mf = MfGuard::startup().unwrap();
        let (device, _) = crate::win_capture::create_d3d11_device().unwrap();
        let manager = create_dxgi_device_manager(&device).unwrap();
        for codec in [VideoCodec::H264, VideoCodec::Hevc] {
            for (w, h) in [
                (938u32, 558u32),
                (1000, 700),
                (642, 382),
                (1918, 1032),
                (300, 200),
            ] {
                let mut enc = MfVideoEncoder::new(codec, w, h, 60, 20_000, None, true).unwrap();
                assert_eq!(enc.codec(), codec);
                let mut on_gpu = MfVideoDecoder::new(codec, w, h, Some(&manager)).unwrap();
                let mut on_cpu = MfVideoDecoder::new(codec, w, h, None).unwrap();
                // Bright, with a dark frame around it.
                let mut nv12 = vec![128u8; (w * h * 3 / 2) as usize];
                for (i, light) in nv12[..(w * h) as usize].iter_mut().enumerate() {
                    let (x, y) = (i as u32 % w, i as u32 / w);
                    let edge = x < 8 || y < 8 || x >= w - 8 || y >= h - 8;
                    *light = if edge { 40 } else { 200 };
                }
                let size = (0, 0, w as i32, h as i32);
                let (mut shown, mut checked) = (0, 0);
                for i in 0..10 {
                    for (packet, _) in enc.encode(None, Some(&nv12), i * 166_667).unwrap() {
                        for picture in on_gpu.decode(&packet, i * 166_667).unwrap() {
                            let DecodedVideoFrame::GpuTexture { crop, .. } = picture else {
                                panic!("not decoded on the GPU");
                            };
                            assert_eq!(crop, size, "{} {w}x{h}", codec.name());
                            shown += 1;
                        }
                        for picture in on_cpu.decode(&packet, i * 166_667).unwrap() {
                            let DecodedVideoFrame::CpuNv12 {
                                width, crop, data, ..
                            } = picture
                            else {
                                panic!("decoded on the GPU");
                            };
                            assert_eq!(crop, size, "{} {w}x{h}", codec.name());
                            let light = |x: u32, y: u32| data[(y * width + x) as usize];
                            for (x, y) in [(w / 2, h - 1), (w - 1, h / 2), (w - 1, h - 1), (3, 3)] {
                                assert!(light(x, y).abs_diff(40) < 12, "{} {x},{y}", light(x, y));
                            }
                            for (x, y) in [(w / 2, h - 12), (w - 12, h / 2), (w / 2, h / 2)] {
                                assert!(light(x, y).abs_diff(200) < 12, "{} {x},{y}", light(x, y));
                            }
                            checked += 1;
                        }
                    }
                }
                assert!(shown >= 9 && checked >= 8, "{shown} {checked}");
            }
        }
    }

    /// How many pictures come out for each one that goes in, with and without the GPU:
    /// `cargo test -p kvm-stream --release -- --ignored --nocapture pictures_held_back`
    #[test]
    #[ignore = "prints what the codecs of this PC hold back"]
    fn pictures_held_back() {
        let _mf = MfGuard::startup().unwrap();
        let (device, _) = crate::win_capture::create_d3d11_device().unwrap();
        let manager = create_dxgi_device_manager(&device).unwrap();
        let (w, h) = (1280u32, 720u32);
        for codec in [VideoCodec::H264, VideoCodec::Hevc] {
            for (hw_enc, gpu) in [(true, true), (true, false), (false, true), (false, false)] {
                let manager = gpu.then_some(&manager);
                let Ok(mut enc) = MfVideoEncoder::new(codec, w, h, 60, 8_000, None, hw_enc) else {
                    continue;
                };
                let mut dec = MfVideoDecoder::new(codec, w, h, manager).unwrap();
                let mut counts = Vec::new();
                for i in 0..40u32 {
                    let mut nv12 = vec![128u8; (w * h * 3 / 2) as usize];
                    nv12[..(w * h) as usize].fill(20 + 5 * i as u8);
                    let pts = i64::from(i) * 166_667;
                    let packets = enc.encode(None, Some(&nv12), pts).unwrap();
                    // The brightness tells which picture it is.
                    let mut seen = Vec::new();
                    for (packet, _) in &packets {
                        for picture in dec.decode(packet, pts).unwrap() {
                            seen.push(match picture {
                                DecodedVideoFrame::CpuNv12 { data, .. } => {
                                    let light = u32::from(data[w as usize * 300 + 500]);
                                    (light.saturating_sub(18) / 5).to_string()
                                }
                                DecodedVideoFrame::GpuTexture { .. } => "gpu".into(),
                            });
                        }
                    }
                    counts.push(format!("{i}:{}>{}", packets.len(), seen.join("+")));
                    std::thread::sleep(Duration::from_millis(16));
                }
                eprintln!(
                    "{} {} GPU {gpu}/{}: picture in, packets > pictures out {}",
                    codec.name(),
                    enc.encoder_name(),
                    dec.uses_d3d_output,
                    counts.join(" ")
                );
            }
        }
    }

    /// The encoder of AMD fills packets up to the bitrate. The decoder takes that for more of the
    /// picture and shows it only when the next one comes, which on a still screen is much later.
    #[test]
    fn a_picture_shows_up_without_waiting_for_the_next_one() {
        let (w, h) = (256u32, 144u32);
        let codec = VideoCodec::H264;
        let nv12 = vec![128u8; (w * h * 3 / 2) as usize];
        for filled in [false, true] {
            let mut enc = MfVideoEncoder::new(codec, w, h, 30, 1500, None, false).unwrap();
            let mut dec = MfVideoDecoder::new(codec, w, h, None).unwrap();
            for i in 0..5 {
                let packets = enc.encode(None, Some(&nv12), i * 333_333).unwrap();
                assert_eq!(packets.len(), 1);
                let mut packet = packets[0].0.clone();
                if filled {
                    packet.extend_from_slice(&[0, 0, 0, 1, 0x0C]);
                    packet.extend_from_slice(&[0xFF; 900]);
                    packet.push(0x80);
                    packet = codec.read_packet(&packet).data;
                }
                assert_eq!(dec.decode(&packet, i * 333_333).unwrap().len(), 1);
            }
        }
    }

    #[test]
    fn mf_h264_decoder_follows_a_resolution_change() {
        let mut dec =
            MfVideoDecoder::new(VideoCodec::H264, 256, 144, None).expect("Microsoft H.264 decoder");
        let mut pts = 0i64;
        for (w, h) in [(256u32, 144u32), (640, 480)] {
            let mut enc = MfVideoEncoder::new(VideoCodec::H264, w, h, 30, 1500, None, false)
                .expect("Microsoft Software H.264 encoder");
            enc.force_keyframe();
            let mut nv12 = vec![96u8; (w * h * 3 / 2) as usize];
            nv12[(w * h) as usize..].fill(128);
            let mut last = None;
            for _ in 0..16 {
                pts += 333_333;
                for (au, _) in enc.encode(None, Some(&nv12), pts).expect("encode") {
                    for frame in dec.decode(&au, pts).expect("decode") {
                        last = Some(match frame {
                            DecodedVideoFrame::GpuTexture { crop, .. }
                            | DecodedVideoFrame::CpuNv12 { crop, .. } => (crop.2, crop.3),
                        });
                    }
                }
            }
            assert_eq!(last, Some((w as i32, h as i32)));
        }
    }
}
