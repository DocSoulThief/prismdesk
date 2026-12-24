//! Native macOS Apple VideoToolbox hardware decoder (HEVC 4:4:4 / HEVC Main / H.264).
//! Runs directly on Apple Silicon & Intel Media Engine with ZERO external FFmpeg dependency!

#![cfg(target_os = "macos")]

use crate::decoder::DecodedFrame;
use anyhow::Result;
use prism_proto::VideoCodec;
use std::ffi::c_void;
use std::ptr;
use tracing::{info, warn};

type OSStatus = i32;
type CFAllocatorRef = *const c_void;
type CFTypeRef = *const c_void;
type CFDictionaryRef = *const c_void;
type CFNumberRef = *const c_void;
type CMFormatDescriptionRef = *const c_void;
type CMBlockBufferRef = *const c_void;
type CMSampleBufferRef = *const c_void;
type CVImageBufferRef = *mut c_void;
type VTDecompressionSessionRef = *mut c_void;

const K_CF_NUMBER_SINT32_TYPE: isize = 3;
const K_CV_PIXEL_FORMAT_TYPE_32BGRA: i32 = 0x4247_5241; // 'BGRA'
const K_CV_PIXEL_BUFFER_LOCK_READ_ONLY: u64 = 1;

#[repr(C)]
#[derive(Clone, Copy)]
struct CMTime {
    value: i64,
    timescale: i32,
    flags: u32,
    epoch: i64,
}

#[repr(C)]
struct VTDecompressionOutputCallbackRecord {
    callback: extern "C" fn(
        decompression_output_ref_con: *mut c_void,
        source_frame_ref_con: *mut c_void,
        status: OSStatus,
        info_flags: u32,
        image_buffer: CVImageBufferRef,
        presentation_time_stamp: CMTime,
        presentation_duration: CMTime,
    ),
    ref_con: *mut c_void,
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    static kCFAllocatorDefault: CFAllocatorRef;
    static kCFAllocatorNull: CFAllocatorRef;
    static kCFBooleanTrue: CFTypeRef;
    static kCFTypeDictionaryKeyCallBacks: c_void;
    static kCFTypeDictionaryValueCallBacks: c_void;

    fn CFRetain(cf: CFTypeRef) -> CFTypeRef;
    fn CFRelease(cf: CFTypeRef);
    fn CFNumberCreate(
        allocator: CFAllocatorRef,
        the_type: isize,
        value_ptr: *const c_void,
    ) -> CFNumberRef;
    fn CFDictionaryCreate(
        allocator: CFAllocatorRef,
        keys: *const *const c_void,
        values: *const *const c_void,
        num_values: isize,
        key_callbacks: *const c_void,
        value_callbacks: *const c_void,
    ) -> CFDictionaryRef;
}

#[link(name = "CoreVideo", kind = "framework")]
extern "C" {
    static kCVPixelBufferPixelFormatTypeKey: CFTypeRef;
    static kCVPixelBufferMetalCompatibilityKey: CFTypeRef;
    static kCVPixelBufferIOSurfacePropertiesKey: CFTypeRef;

    fn CVPixelBufferLockBaseAddress(pixel_buffer: CVImageBufferRef, lock_flags: u64) -> i32;
    fn CVPixelBufferUnlockBaseAddress(pixel_buffer: CVImageBufferRef, unlock_flags: u64) -> i32;
    fn CVPixelBufferGetBaseAddress(pixel_buffer: CVImageBufferRef) -> *const u8;
    fn CVPixelBufferGetBytesPerRow(pixel_buffer: CVImageBufferRef) -> usize;
    fn CVPixelBufferGetWidth(pixel_buffer: CVImageBufferRef) -> usize;
    fn CVPixelBufferGetHeight(pixel_buffer: CVImageBufferRef) -> usize;
    fn CVPixelBufferGetIOSurface(pixel_buffer: CVImageBufferRef) -> *mut c_void;
}

/// RAII-retained macOS `CVPixelBufferRef` backed by an `IOSurface` for zero-copy Metal GPU rendering.
pub struct RetainedPixelBuffer {
    ptr: CVImageBufferRef,
    pub width: u32,
    pub height: u32,
}

unsafe impl Send for RetainedPixelBuffer {}
unsafe impl Sync for RetainedPixelBuffer {}

impl std::fmt::Debug for RetainedPixelBuffer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RetainedPixelBuffer")
            .field("width", &self.width)
            .field("height", &self.height)
            .finish()
    }
}

impl RetainedPixelBuffer {
    pub fn as_ptr(&self) -> *mut c_void {
        self.ptr
    }

    /// Fallback CPU readback (used only for rare 15s thumbnail snapshots or if Metal import fails).
    pub fn copy_bgra(&self) -> Vec<u8> {
        unsafe {
            if self.ptr.is_null()
                || CVPixelBufferLockBaseAddress(self.ptr, K_CV_PIXEL_BUFFER_LOCK_READ_ONLY) != 0
            {
                return Vec::new();
            }
            let width = CVPixelBufferGetWidth(self.ptr);
            let height = CVPixelBufferGetHeight(self.ptr);
            let stride = CVPixelBufferGetBytesPerRow(self.ptr);
            let base = CVPixelBufferGetBaseAddress(self.ptr);
            let row_bytes = width * 4;
            let mut bgra = Vec::with_capacity(row_bytes * height);
            if !base.is_null() && width > 0 && height > 0 {
                if stride == row_bytes {
                    bgra.extend_from_slice(std::slice::from_raw_parts(base, row_bytes * height));
                } else {
                    for y in 0..height {
                        bgra.extend_from_slice(std::slice::from_raw_parts(
                            base.add(y * stride),
                            row_bytes,
                        ));
                    }
                }
            }
            let _ = CVPixelBufferUnlockBaseAddress(self.ptr, K_CV_PIXEL_BUFFER_LOCK_READ_ONLY);
            bgra
        }
    }
}

impl Drop for RetainedPixelBuffer {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe { CFRelease(self.ptr) };
            self.ptr = ptr::null_mut();
        }
    }
}

#[link(name = "CoreMedia", kind = "framework")]
extern "C" {
    fn CMVideoFormatDescriptionCreateFromHEVCParameterSets(
        allocator: CFAllocatorRef,
        parameter_set_count: usize,
        parameter_set_pointers: *const *const u8,
        parameter_set_sizes: *const usize,
        nal_unit_header_length: i32,
        extensions: CFDictionaryRef,
        format_description_out: *mut CMFormatDescriptionRef,
    ) -> OSStatus;

    fn CMVideoFormatDescriptionCreateFromH264ParameterSets(
        allocator: CFAllocatorRef,
        parameter_set_count: usize,
        parameter_set_pointers: *const *const u8,
        parameter_set_sizes: *const usize,
        nal_unit_header_length: i32,
        format_description_out: *mut CMFormatDescriptionRef,
    ) -> OSStatus;

    fn CMBlockBufferCreateWithMemoryBlock(
        structure_allocator: CFAllocatorRef,
        memory_block: *mut c_void,
        block_length: usize,
        block_allocator: CFAllocatorRef,
        custom_block_source: *const c_void,
        offset_to_data: usize,
        data_length: usize,
        flags: u32,
        block_buffer_out: *mut CMBlockBufferRef,
    ) -> OSStatus;

    fn CMSampleBufferCreateReady(
        allocator: CFAllocatorRef,
        data_buffer: CMBlockBufferRef,
        format_description: CMFormatDescriptionRef,
        num_samples: isize,
        num_sample_timing_entries: isize,
        sample_timing_array: *const c_void,
        num_sample_size_entries: isize,
        sample_size_array: *const usize,
        sample_buffer_out: *mut CMSampleBufferRef,
    ) -> OSStatus;
}

#[link(name = "VideoToolbox", kind = "framework")]
extern "C" {
    static kVTDecompressionPropertyKey_RealTime: CFTypeRef;

    fn VTDecompressionSessionCreate(
        allocator: CFAllocatorRef,
        video_format_description: CMFormatDescriptionRef,
        video_decoder_specification: CFDictionaryRef,
        destination_image_buffer_attributes: CFDictionaryRef,
        output_callback: *const VTDecompressionOutputCallbackRecord,
        decompression_session_out: *mut VTDecompressionSessionRef,
    ) -> OSStatus;

    fn VTSessionSetProperty(
        session: VTDecompressionSessionRef,
        property_key: CFTypeRef,
        property_value: CFTypeRef,
    ) -> OSStatus;

    fn VTDecompressionSessionDecodeFrame(
        session: VTDecompressionSessionRef,
        sample_buffer: CMSampleBufferRef,
        decode_flags: u32,
        source_frame_ref_con: *mut c_void,
        info_flags_out: *mut u32,
    ) -> OSStatus;

    fn VTDecompressionSessionInvalidate(session: VTDecompressionSessionRef);
}

extern "C" fn vt_output_callback(
    _decompression_output_ref_con: *mut c_void,
    source_frame_ref_con: *mut c_void,
    status: OSStatus,
    _info_flags: u32,
    image_buffer: CVImageBufferRef,
    _pts: CMTime,
    _duration: CMTime,
) {
    if status != 0 || image_buffer.is_null() || source_frame_ref_con.is_null() {
        return;
    }
    unsafe {
        let width = CVPixelBufferGetWidth(image_buffer);
        let height = CVPixelBufferGetHeight(image_buffer);
        if width == 0 || height == 0 {
            return;
        }
        // Fast zero-copy path: retain IOSurface-backed CVPixelBuffer directly for Metal GPU sampling!
        if !CVPixelBufferGetIOSurface(image_buffer).is_null() {
            CFRetain(image_buffer);
            let slot = &mut *(source_frame_ref_con as *mut Option<DecodedFrame>);
            *slot = Some(DecodedFrame::MetalSurface(std::sync::Arc::new(
                RetainedPixelBuffer {
                    ptr: image_buffer,
                    width: width as u32,
                    height: height as u32,
                },
            )));
            return;
        }
        if CVPixelBufferLockBaseAddress(image_buffer, K_CV_PIXEL_BUFFER_LOCK_READ_ONLY) != 0 {
            return;
        }
        let stride = CVPixelBufferGetBytesPerRow(image_buffer);
        let base = CVPixelBufferGetBaseAddress(image_buffer);

        if !base.is_null() && width > 0 && height > 0 {
            let copy_t0 = std::time::Instant::now();
            let row_bytes = width * 4;
            let total_bytes = row_bytes * height;
            let mut bgra = Vec::with_capacity(total_bytes);
            if stride == row_bytes {
                let src = std::slice::from_raw_parts(base, total_bytes);
                bgra.extend_from_slice(src);
            } else {
                for y in 0..height {
                    let src_row = std::slice::from_raw_parts(base.add(y * stride), row_bytes);
                    bgra.extend_from_slice(src_row);
                }
            }
            let copy_us = copy_t0.elapsed().as_micros() as u64;
            static PROFILE_ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            if *PROFILE_ENABLED.get_or_init(|| std::env::var_os("PRISMDESK_PROFILE_COPY").is_some())
            {
                static SAMPLES: std::sync::OnceLock<parking_lot::Mutex<Vec<u64>>> =
                    std::sync::OnceLock::new();
                let mut s = SAMPLES.get_or_init(|| parking_lot::Mutex::new(Vec::new())).lock();
                s.push(copy_us);
                if s.len() >= 60 {
                    s.sort_unstable();
                    let p50 = s[s.len() / 2] as f64 / 1000.0;
                    let p95 = s[(s.len() * 95) / 100] as f64 / 1000.0;
                    tracing::info!(
                        width,
                        height,
                        bytes = row_bytes * height,
                        vt_copy_p50_ms = p50,
                        vt_copy_p95_ms = p95,
                        "Mac VideoToolbox CVPixelBuffer -> Vec<u8> copy overhead"
                    );
                    s.clear();
                }
            }
            let slot = &mut *(source_frame_ref_con as *mut Option<DecodedFrame>);
            *slot = Some(DecodedFrame::Bgra8 {
                width: width as u32,
                height: height as u32,
                bgra,
            });
        }

        let _ = CVPixelBufferUnlockBaseAddress(image_buffer, K_CV_PIXEL_BUFFER_LOCK_READ_ONLY);
    }
}

pub struct VideoToolboxDecoder {
    codec: VideoCodec,
    format_desc: CMFormatDescriptionRef,
    session: VTDecompressionSessionRef,
    vps: Option<Vec<u8>>,
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
}

unsafe impl Send for VideoToolboxDecoder {}

impl VideoToolboxDecoder {
    pub fn new(codec: VideoCodec) -> Self {
        Self {
            codec,
            format_desc: ptr::null(),
            session: ptr::null_mut(),
            vps: None,
            sps: None,
            pps: None,
        }
    }

    pub fn decode_annex_b(&mut self, data: &[u8]) -> Result<Option<DecodedFrame>> {
        let nals = split_annex_b_nals(data);
        if nals.is_empty() {
            return Ok(None);
        }

        let is_hevc = matches!(self.codec, VideoCodec::Hevc444 | VideoCodec::HevcHardware);
        let mut params_updated = false;
        let mut avcc_payload = Vec::with_capacity(data.len() + 64);

        for nal in nals {
            if nal.is_empty() {
                continue;
            }
            if is_hevc {
                let nal_type = (nal[0] >> 1) & 0x3f;
                match nal_type {
                    32 => {
                        if self.vps.as_deref() != Some(nal) {
                            self.vps = Some(nal.to_vec());
                            params_updated = true;
                        }
                    }
                    33 => {
                        if self.sps.as_deref() != Some(nal) {
                            self.sps = Some(nal.to_vec());
                            params_updated = true;
                        }
                    }
                    34 => {
                        if self.pps.as_deref() != Some(nal) {
                            self.pps = Some(nal.to_vec());
                            params_updated = true;
                        }
                    }
                    0..=31 => {
                        avcc_payload.extend_from_slice(&(nal.len() as u32).to_be_bytes());
                        avcc_payload.extend_from_slice(nal);
                    }
                    _ => {}
                }
            } else {
                let nal_type = nal[0] & 0x1f;
                match nal_type {
                    7 => {
                        if self.sps.as_deref() != Some(nal) {
                            self.sps = Some(nal.to_vec());
                            params_updated = true;
                        }
                    }
                    8 => {
                        if self.pps.as_deref() != Some(nal) {
                            self.pps = Some(nal.to_vec());
                            params_updated = true;
                        }
                    }
                    1..=5 => {
                        avcc_payload.extend_from_slice(&(nal.len() as u32).to_be_bytes());
                        avcc_payload.extend_from_slice(nal);
                    }
                    _ => {}
                }
            }
        }

        if params_updated || self.session.is_null() {
            self.recreate_session(is_hevc)?;
        }

        if self.session.is_null() || avcc_payload.is_empty() {
            return Ok(None);
        }

        unsafe {
            let mut block_buf: CMBlockBufferRef = ptr::null();
            let status = CMBlockBufferCreateWithMemoryBlock(
                kCFAllocatorDefault,
                avcc_payload.as_mut_ptr() as *mut c_void,
                avcc_payload.len(),
                kCFAllocatorNull,
                ptr::null(),
                0,
                avcc_payload.len(),
                0,
                &mut block_buf,
            );
            if status != 0 || block_buf.is_null() {
                anyhow::bail!("CMBlockBufferCreateWithMemoryBlock failed: {status}");
            }

            let sample_size = avcc_payload.len();
            let mut sample_buf: CMSampleBufferRef = ptr::null();
            let s_status = CMSampleBufferCreateReady(
                kCFAllocatorDefault,
                block_buf,
                self.format_desc,
                1,
                0,
                ptr::null(),
                1,
                &sample_size,
                &mut sample_buf,
            );
            CFRelease(block_buf);
            if s_status != 0 || sample_buf.is_null() {
                anyhow::bail!("CMSampleBufferCreateReady failed: {s_status}");
            }

            let mut decoded: Option<DecodedFrame> = None;
            let mut info_flags: u32 = 0;
            // decode_flags = 0 -> synchronous decode for minimal 1-frame remote desktop latency
            let dec_status = VTDecompressionSessionDecodeFrame(
                self.session,
                sample_buf,
                0,
                &mut decoded as *mut Option<DecodedFrame> as *mut c_void,
                &mut info_flags,
            );
            CFRelease(sample_buf);

            if dec_status != 0 {
                warn!(codec = ?self.codec, status = dec_status, "VideoToolbox decode returned error");
                anyhow::bail!("VideoToolbox decode error: {dec_status}");
            }
            Ok(decoded)
        }
    }

    fn recreate_session(&mut self, is_hevc: bool) -> Result<()> {
        let mut ptrs: Vec<*const u8> = Vec::new();
        let mut sizes: Vec<usize> = Vec::new();

        if is_hevc {
            let (Some(ref vps), Some(ref sps), Some(ref pps)) = (&self.vps, &self.sps, &self.pps)
            else {
                return Ok(());
            };
            ptrs.extend([vps.as_ptr(), sps.as_ptr(), pps.as_ptr()]);
            sizes.extend([vps.len(), sps.len(), pps.len()]);
        } else {
            let (Some(ref sps), Some(ref pps)) = (&self.sps, &self.pps) else {
                return Ok(());
            };
            ptrs.extend([sps.as_ptr(), pps.as_ptr()]);
            sizes.extend([sps.len(), pps.len()]);
        }

        self.cleanup();

        unsafe {
            let mut fmt_desc: CMFormatDescriptionRef = ptr::null();
            let status = if is_hevc {
                CMVideoFormatDescriptionCreateFromHEVCParameterSets(
                    kCFAllocatorDefault,
                    ptrs.len(),
                    ptrs.as_ptr(),
                    sizes.as_ptr(),
                    4,
                    ptr::null(),
                    &mut fmt_desc,
                )
            } else {
                CMVideoFormatDescriptionCreateFromH264ParameterSets(
                    kCFAllocatorDefault,
                    ptrs.len(),
                    ptrs.as_ptr(),
                    sizes.as_ptr(),
                    4,
                    &mut fmt_desc,
                )
            };
            if status != 0 || fmt_desc.is_null() {
                anyhow::bail!("CreateFormatDescription failed: {status}");
            }

            let pix_fmt = K_CV_PIXEL_FORMAT_TYPE_32BGRA;
            let num_ref = CFNumberCreate(
                kCFAllocatorDefault,
                K_CF_NUMBER_SINT32_TYPE,
                &pix_fmt as *const i32 as *const c_void,
            );
            let empty_dict = CFDictionaryCreate(
                kCFAllocatorDefault,
                ptr::null(),
                ptr::null(),
                0,
                &kCFTypeDictionaryKeyCallBacks as *const c_void,
                &kCFTypeDictionaryValueCallBacks as *const c_void,
            );
            let keys = [
                kCVPixelBufferPixelFormatTypeKey,
                kCVPixelBufferMetalCompatibilityKey,
                kCVPixelBufferIOSurfacePropertiesKey,
            ];
            let vals = [num_ref, kCFBooleanTrue, empty_dict];
            let dest_attrs = CFDictionaryCreate(
                kCFAllocatorDefault,
                keys.as_ptr(),
                vals.as_ptr(),
                3,
                &kCFTypeDictionaryKeyCallBacks as *const c_void,
                &kCFTypeDictionaryValueCallBacks as *const c_void,
            );
            CFRelease(empty_dict);
            CFRelease(num_ref);

            let cb = VTDecompressionOutputCallbackRecord {
                callback: vt_output_callback,
                ref_con: ptr::null_mut(),
            };
            let mut session: VTDecompressionSessionRef = ptr::null_mut();
            let vt_status = VTDecompressionSessionCreate(
                kCFAllocatorDefault,
                fmt_desc,
                ptr::null(),
                dest_attrs,
                &cb,
                &mut session,
            );
            CFRelease(dest_attrs);

            if vt_status != 0 || session.is_null() {
                CFRelease(fmt_desc);
                anyhow::bail!("VTDecompressionSessionCreate failed: {vt_status}");
            }

            // Enable RealTime decoding so Apple Media Engine outputs frames immediately with zero buffering
            let _ = VTSessionSetProperty(
                session,
                kVTDecompressionPropertyKey_RealTime,
                kCFBooleanTrue,
            );

            self.format_desc = fmt_desc;
            self.session = session;
            info!(codec = ?self.codec, "Apple VideoToolbox native hardware decoder initialized (RealTime)");
        }
        Ok(())
    }

    fn cleanup(&mut self) {
        unsafe {
            if !self.session.is_null() {
                VTDecompressionSessionInvalidate(self.session);
                CFRelease(self.session as CFTypeRef);
                self.session = ptr::null_mut();
            }
            if !self.format_desc.is_null() {
                CFRelease(self.format_desc);
                self.format_desc = ptr::null();
            }
        }
    }
}

impl Drop for VideoToolboxDecoder {
    fn drop(&mut self) {
        self.cleanup();
    }
}

fn split_annex_b_nals(data: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 < data.len() {
        if data[i] == 0 && data[i + 1] == 0 {
            if data[i + 2] == 1 {
                starts.push((i, 3));
                i += 3;
                continue;
            } else if i + 3 < data.len() && data[i + 2] == 0 && data[i + 3] == 1 {
                starts.push((i, 4));
                i += 4;
                continue;
            }
        }
        i += 1;
    }

    let mut out = Vec::with_capacity(starts.len());
    for idx in 0..starts.len() {
        let (pos, sc_len) = starts[idx];
        let end = if idx + 1 < starts.len() {
            starts[idx + 1].0
        } else {
            data.len()
        };
        if pos + sc_len < end {
            out.push(&data[pos + sc_len..end]);
        }
    }
    out
}
