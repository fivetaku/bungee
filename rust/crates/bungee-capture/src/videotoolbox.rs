//! Hardware H.264 Constrained Baseline Level 3.1 encoder backed by macOS VideoToolbox.
//!
//! Converts VideoToolbox AVCC output to WebRTC Annex-B and prepends in-band SPS + PPS
//! NAL units before every IDR keyframe, while carrying `FrameTimestamps` intact via
//! `sourceFrameRefcon`.

use std::ffi::c_void;
use std::ptr;
use std::sync::{Arc, Mutex};

use bungee_protocol::video::{target_bitrate_bps, validate_fps};
use core_foundation::base::TCFType;
use core_foundation::boolean::CFBoolean;
use core_foundation::dictionary::CFMutableDictionary;
use core_foundation::number::CFNumber;
use core_foundation::string::CFStringRef;

use crate::{CaptureError, EncodedFrame, FrameTimestamps};

const K_CM_VIDEO_CODEC_TYPE_H264: u32 = 0x6176_6331; // 'avc1'

#[repr(C)]
#[derive(Clone, Copy)]
struct CMTime {
    value: i64,
    timescale: i32,
    flags: u32,
    epoch: i64,
}

impl CMTime {
    const INVALID: CMTime = CMTime { value: 0, timescale: 0, flags: 0, epoch: 0 };
    fn make(value: i64, timescale: i32) -> Self {
        CMTime { value, timescale, flags: 1 /* kCMTimeFlags_Valid */, epoch: 0 }
    }
}

#[link(name = "VideoToolbox", kind = "framework")]
extern "C" {
    static kVTCompressionPropertyKey_RealTime: CFStringRef;
    static kVTCompressionPropertyKey_AllowFrameReordering: CFStringRef;
    static kVTCompressionPropertyKey_ProfileLevel: CFStringRef;
    static kVTCompressionPropertyKey_AverageBitRate: CFStringRef;
    static kVTCompressionPropertyKey_ExpectedFrameRate: CFStringRef;
    static kVTCompressionPropertyKey_MaxKeyFrameInterval: CFStringRef;
    static kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration: CFStringRef;
    static kVTProfileLevel_H264_Baseline_3_1: CFStringRef;
    static kVTEncodeFrameOptionKey_ForceKeyFrame: CFStringRef;
    static kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder: CFStringRef;

    fn VTCompressionSessionCreate(
        allocator: *const c_void,
        width: i32,
        height: i32,
        codec_type: u32,
        encoder_specification: *const c_void,
        source_image_buffer_attributes: *const c_void,
        compressed_data_allocator: *const c_void,
        output_callback: extern "C" fn(
            output_callback_refcon: *mut c_void,
            source_frame_refcon: *mut c_void,
            status: i32,
            info_flags: u32,
            sample_buffer: *mut c_void,
        ),
        output_callback_refcon: *mut c_void,
        session_out: *mut *mut c_void,
    ) -> i32;

    fn VTSessionSetProperty(session: *mut c_void, key: CFStringRef, value: *const c_void) -> i32;
    fn VTCompressionSessionPrepareToEncodeFrames(session: *mut c_void) -> i32;
    fn VTCompressionSessionEncodeFrame(
        session: *mut c_void,
        image_buffer: *mut c_void,
        pts: CMTime,
        duration: CMTime,
        frame_properties: *const c_void,
        source_frame_refcon: *mut c_void,
        info_flags_out: *mut u32,
    ) -> i32;
    fn VTCompressionSessionCompleteFrames(session: *mut c_void, until_pts: CMTime) -> i32;
    fn VTCompressionSessionInvalidate(session: *mut c_void);
}

#[link(name = "CoreMedia", kind = "framework")]
extern "C" {
    static kCMSampleAttachmentKey_NotSync: *const c_void;

    fn CMSampleBufferGetSampleAttachmentsArray(
        sbuf: *mut c_void,
        create_if_necessary: bool,
    ) -> *const c_void;
    fn CMSampleBufferGetFormatDescription(sbuf: *mut c_void) -> *const c_void;
    fn CMSampleBufferGetDataBuffer(sbuf: *mut c_void) -> *mut c_void;
    fn CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
        video_desc: *const c_void,
        param_set_index: usize,
        param_set_ptr_out: *mut *const u8,
        param_set_size_out: *mut usize,
        param_set_count_out: *mut usize,
        nal_unit_header_length_out: *mut i32,
    ) -> i32;
    fn CMBlockBufferGetDataLength(the_buffer: *mut c_void) -> usize;
    fn CMBlockBufferCopyDataBytes(
        the_buffer: *mut c_void,
        offset_to_data: usize,
        data_length: usize,
        destination: *mut c_void,
    ) -> i32;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFArrayGetCount(the_array: *const c_void) -> isize;
    fn CFArrayGetValueAtIndex(the_array: *const c_void, idx: isize) -> *const c_void;
    fn CFDictionaryGetValueIfPresent(
        the_dict: *const c_void,
        key: *const c_void,
        value: *mut *const c_void,
    ) -> u8;
    fn CFBooleanGetValue(boolean: *const c_void) -> u8;
    fn CFRelease(cf: *const c_void);
}

struct CallbackSink {
    width: u32,
    height: u32,
    on_frame: Mutex<Box<dyn FnMut(EncodedFrame) + Send>>,
    /// Asynchronous encode failures reported by the output callback (status != 0 or empty output).
    async_errors: std::sync::Arc<std::sync::atomic::AtomicU32>,
    last_async_status: std::sync::Arc<std::sync::atomic::AtomicI32>,
}

/// Hardware H.264 encoder session backed by Apple VideoToolbox.
pub struct VtH264Encoder {
    session: *mut c_void,
    width: u32,
    height: u32,
    fps: f64,
    frame_index: u64,
    idr_interval: u64,
    force_next_idr: bool,
    hardware: bool,
    callback_ctx: *mut CallbackSink,
    async_errors: std::sync::Arc<std::sync::atomic::AtomicU32>,
    last_async_status: std::sync::Arc<std::sync::atomic::AtomicI32>,
}

unsafe impl Send for VtH264Encoder {}

impl VtH264Encoder {
    pub fn new<F>(width: u32, height: u32, fps: f64, on_frame: F) -> Result<Self, CaptureError>
    where
        F: FnMut(EncodedFrame) + Send + 'static,
    {
        Self::new_with_hardware(width, height, fps, true, on_frame)
    }

    pub fn new_with_hardware<F>(
        width: u32,
        height: u32,
        fps: f64,
        allow_hw: bool,
        on_frame: F,
    ) -> Result<Self, CaptureError>
    where
        F: FnMut(EncodedFrame) + Send + 'static,
    {
        if width < 16 || height < 16 || width % 2 != 0 || height % 2 != 0 {
            return Err(CaptureError::Config(format!(
                "H.264 dimensions must be even and >= 16, got {width}x{height}"
            )));
        }
        let fps = validate_fps(fps).map_err(|e| CaptureError::Config(e.to_string()))?;
        let idr_interval = ((fps.round() as u64) * 2).max(2);

        let async_errors = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
        let last_async_status = std::sync::Arc::new(std::sync::atomic::AtomicI32::new(0));
        let ctx = Box::into_raw(Box::new(CallbackSink {
            width,
            height,
            on_frame: Mutex::new(Box::new(on_frame)),
            async_errors: std::sync::Arc::clone(&async_errors),
            last_async_status: std::sync::Arc::clone(&last_async_status),
        }));

        let mut enc_spec: Option<CFMutableDictionary<*const c_void, *const c_void>> = None;
        let spec_ptr = if !allow_hw {
            let mut d = CFMutableDictionary::new();
            unsafe {
                d.set(
                    kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder
                        .cast::<c_void>(),
                    CFBoolean::false_value().as_CFTypeRef(),
                );
            }
            let p = d.as_concrete_TypeRef().cast::<c_void>();
            enc_spec = Some(d);
            p
        } else {
            ptr::null()
        };

        let mut session: *mut c_void = ptr::null_mut();
        let status = unsafe {
            VTCompressionSessionCreate(
                ptr::null(),
                width as i32,
                height as i32,
                K_CM_VIDEO_CODEC_TYPE_H264,
                spec_ptr,
                ptr::null(),
                ptr::null(),
                vt_output_callback,
                ctx.cast::<c_void>(),
                &mut session,
            )
        };
        drop(enc_spec);
        if status != 0 || session.is_null() {
            unsafe {
                drop(Box::from_raw(ctx));
            }
            return Err(CaptureError::VideoToolbox {
                status,
                context: "VTCompressionSessionCreate",
            });
        }

        let bitrate = target_bitrate_bps(width, height, fps) as i32;
        let bitrate_num = CFNumber::from(bitrate);
        let fps_num = CFNumber::from(fps);
        let idr_num = CFNumber::from(idr_interval as i32);
        let idr_dur_num = CFNumber::from(2.0_f64);

        unsafe {
            set_prop(session, kVTCompressionPropertyKey_RealTime, CFBoolean::true_value().as_CFTypeRef())?;
            set_prop(
                session,
                kVTCompressionPropertyKey_AllowFrameReordering,
                CFBoolean::false_value().as_CFTypeRef(),
            )?;
            set_prop(
                session,
                kVTCompressionPropertyKey_ProfileLevel,
                kVTProfileLevel_H264_Baseline_3_1.cast::<c_void>(),
            )?;
            set_prop(session, kVTCompressionPropertyKey_AverageBitRate, bitrate_num.as_CFTypeRef())?;
            set_prop(session, kVTCompressionPropertyKey_ExpectedFrameRate, fps_num.as_CFTypeRef())?;
            set_prop(session, kVTCompressionPropertyKey_MaxKeyFrameInterval, idr_num.as_CFTypeRef())?;
            set_prop(
                session,
                kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration,
                idr_dur_num.as_CFTypeRef(),
            )?;

            let prep = VTCompressionSessionPrepareToEncodeFrames(session);
            if prep != 0 {
                VTCompressionSessionInvalidate(session);
                CFRelease(session);
                drop(Box::from_raw(ctx));
                return Err(CaptureError::VideoToolbox {
                    status: prep,
                    context: "VTCompressionSessionPrepareToEncodeFrames",
                });
            }
        }

        Ok(Self {
            session,
            width,
            height,
            fps,
            frame_index: 0,
            idr_interval,
            force_next_idr: false,
            hardware: allow_hw,
            callback_ctx: ctx,
            async_errors,
            last_async_status,
        })
    }

    pub fn is_hardware(&self) -> bool {
        self.hardware
    }

    pub fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Forces the next encoded frame to be an IDR (e.g. after connect or a PLI/FIR request).
    pub fn request_keyframe(&mut self) {
        self.force_next_idr = true;
    }

    /// Takes and resets the count of asynchronous encode failures, with the last OSStatus seen.
    pub fn take_async_errors(&self) -> (u32, i32) {
        use std::sync::atomic::Ordering;
        let n = self.async_errors.swap(0, Ordering::AcqRel);
        (n, self.last_async_status.load(Ordering::Acquire))
    }

    /// Encodes a `CVPixelBufferRef` directly in hardware, forcing deterministic IDR keyframes
    /// on frame 0 and every `fps * 2` frames while preserving `timestamps` end-to-end.
    ///
    /// # Safety
    /// `pixel_buffer` must be a valid non-null `CVPixelBufferRef`.
    pub unsafe fn encode_pixel_buffer(
        &mut self,
        pixel_buffer: *mut c_void,
        timestamps: FrameTimestamps,
    ) -> Result<(), CaptureError> {
        if pixel_buffer.is_null() {
            return Err(CaptureError::Config("null CVPixelBuffer".into()));
        }
        let force_idr = self.force_next_idr
            || self.frame_index == 0
            || self.frame_index % self.idr_interval == 0;
        self.force_next_idr = false;
        let pts = CMTime::make(self.frame_index as i64, self.fps.round().max(1.0) as i32);
        let dur = CMTime::make(1, self.fps.round().max(1.0) as i32);
        self.frame_index += 1;

        let mut props_dict: Option<CFMutableDictionary<*const c_void, *const c_void>> = None;
        let props_ptr = if force_idr {
            let mut d = CFMutableDictionary::new();
            d.set(
                kVTEncodeFrameOptionKey_ForceKeyFrame.cast::<c_void>(),
                CFBoolean::true_value().as_CFTypeRef(),
            );
            let p = d.as_concrete_TypeRef().cast::<c_void>();
            props_dict = Some(d);
            p
        } else {
            ptr::null()
        };

        let refcon = Box::into_raw(Box::new(timestamps)).cast::<c_void>();
        let mut info_flags = 0u32;
        let status = VTCompressionSessionEncodeFrame(
            self.session,
            pixel_buffer,
            pts,
            dur,
            props_ptr,
            refcon,
            &mut info_flags,
        );
        drop(props_dict);
        if status != 0 {
            drop(Box::from_raw(refcon.cast::<FrameTimestamps>()));
            return Err(CaptureError::VideoToolbox {
                status,
                context: "VTCompressionSessionEncodeFrame",
            });
        }
        Ok(())
    }

    /// Flushes all pending asynchronous frames before inspection or teardown.
    pub fn flush(&mut self) -> Result<(), CaptureError> {
        let status = unsafe { VTCompressionSessionCompleteFrames(self.session, CMTime::INVALID) };
        if status != 0 {
            return Err(CaptureError::VideoToolbox {
                status,
                context: "VTCompressionSessionCompleteFrames",
            });
        }
        Ok(())
    }
}

impl Drop for VtH264Encoder {
    fn drop(&mut self) {
        unsafe {
            let _ = VTCompressionSessionCompleteFrames(self.session, CMTime::INVALID);
            VTCompressionSessionInvalidate(self.session);
            CFRelease(self.session);
            drop(Box::from_raw(self.callback_ctx));
        }
    }
}

unsafe fn set_prop(
    session: *mut c_void,
    key: CFStringRef,
    val: *const c_void,
) -> Result<(), CaptureError> {
    let status = VTSessionSetProperty(session, key, val);
    if status != 0 {
        return Err(CaptureError::VideoToolbox { status, context: "VTSessionSetProperty" });
    }
    Ok(())
}

/// Converts AVCC length-prefixed NAL units into Annex-B (`00 00 00 01`) bitstream.
pub fn avcc_to_annex_b(
    avcc: &[u8],
    nal_len_size: usize,
    sps_pps: Option<(&[u8], &[u8])>,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(avcc.len() + 64);
    if let Some((sps, pps)) = sps_pps {
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(sps);
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(pps);
    }
    let mut offset = 0;
    while offset + nal_len_size <= avcc.len() {
        let mut nalu_len = 0usize;
        for b in &avcc[offset..offset + nal_len_size] {
            nalu_len = (nalu_len << 8) | (*b as usize);
        }
        offset += nal_len_size;
        if nalu_len == 0 || offset + nalu_len > avcc.len() {
            break;
        }
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(&avcc[offset..offset + nalu_len]);
        offset += nalu_len;
    }
    out
}

extern "C" fn vt_output_callback(
    output_callback_refcon: *mut c_void,
    source_frame_refcon: *mut c_void,
    status: i32,
    _info_flags: u32,
    sample_buffer: *mut c_void,
) {
    let timestamps = if !source_frame_refcon.is_null() {
        unsafe { *Box::from_raw(source_frame_refcon.cast::<FrameTimestamps>()) }
    } else {
        FrameTimestamps::now()
    };

    if output_callback_refcon.is_null() {
        return;
    }
    let sink = unsafe { &*output_callback_refcon.cast::<CallbackSink>() };
    let record_err = |st: i32| {
        use std::sync::atomic::Ordering;
        sink.async_errors.fetch_add(1, Ordering::AcqRel);
        sink.last_async_status.store(st, Ordering::Release);
    };
    if status != 0 || sample_buffer.is_null() {
        record_err(if status != 0 { status } else { -1 });
        return;
    }

    // Determine whether this sample is a sync (IDR) frame.
    let is_keyframe = unsafe {
        let arr = CMSampleBufferGetSampleAttachmentsArray(sample_buffer, false);
        if arr.is_null() || CFArrayGetCount(arr) <= 0 {
            true
        } else {
            let dict = CFArrayGetValueAtIndex(arr, 0);
            let mut val: *const c_void = ptr::null();
            let present = CFDictionaryGetValueIfPresent(dict, kCMSampleAttachmentKey_NotSync, &mut val);
            if present == 0 || val.is_null() {
                true
            } else {
                CFBooleanGetValue(val) == 0
            }
        }
    };

    let mut nal_header_len = 4i32;
    let mut sps_slice: Option<&[u8]> = None;
    let mut pps_slice: Option<&[u8]> = None;

    unsafe {
        let fmt = CMSampleBufferGetFormatDescription(sample_buffer);
        if !fmt.is_null() {
            let mut sps_ptr: *const u8 = ptr::null();
            let mut sps_len = 0usize;
            let mut count = 0usize;
            let st0 = CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                fmt,
                0,
                &mut sps_ptr,
                &mut sps_len,
                &mut count,
                &mut nal_header_len,
            );
            if st0 == 0 && !sps_ptr.is_null() && sps_len > 0 && is_keyframe {
                let mut pps_ptr: *const u8 = ptr::null();
                let mut pps_len = 0usize;
                let st1 = CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                    fmt,
                    1,
                    &mut pps_ptr,
                    &mut pps_len,
                    ptr::null_mut(),
                    ptr::null_mut(),
                );
                if st1 == 0 && !pps_ptr.is_null() && pps_len > 0 {
                    sps_slice = Some(std::slice::from_raw_parts(sps_ptr, sps_len));
                    pps_slice = Some(std::slice::from_raw_parts(pps_ptr, pps_len));
                }
            }
        }
    }

    let block = unsafe { CMSampleBufferGetDataBuffer(sample_buffer) };
    if block.is_null() {
        record_err(-2);
        return;
    }
    let total_len = unsafe { CMBlockBufferGetDataLength(block) };
    if total_len == 0 {
        record_err(-3);
        return;
    }
    let mut avcc = vec![0u8; total_len];
    let copy_status = unsafe {
        CMBlockBufferCopyDataBytes(block, 0, total_len, avcc.as_mut_ptr().cast::<c_void>())
    };
    if copy_status != 0 {
        record_err(copy_status);
        return;
    }

    let nal_len_size = nal_header_len.clamp(1, 4) as usize;
    let annex_b = avcc_to_annex_b(&avcc, nal_len_size, sps_slice.zip(pps_slice));
    if annex_b.is_empty() {
        record_err(-4);
        return;
    }

    let frame = EncodedFrame {
        annex_b,
        width: sink.width,
        height: sink.height,
        is_keyframe,
        timestamps,
    };
    if let Ok(mut cb) = sink.on_frame.lock() {
        cb(frame);
    }
}

/// Allocates a synthetic NV12 `CVPixelBuffer` with a 16x10 fiducial luminance pattern
/// and encodes it through Apple VideoToolbox (automatically falling back to software
/// VideoToolbox H.264 if hardware returns `kVTSessionMalfunctionErr` e.g. while screen-locked).
pub fn encode_synthetic_fiducial_sequence(
    width: u32,
    height: u32,
    fps: f64,
    frame_count: usize,
) -> Result<Vec<EncodedFrame>, CaptureError> {
    let hw_frames = encode_synthetic_with_mode(width, height, fps, frame_count, true)?;
    if !hw_frames.is_empty() || frame_count == 0 {
        return Ok(hw_frames);
    }
    encode_synthetic_with_mode(width, height, fps, frame_count, false)
}

fn encode_synthetic_with_mode(
    width: u32,
    height: u32,
    fps: f64,
    frame_count: usize,
    allow_hw: bool,
) -> Result<Vec<EncodedFrame>, CaptureError> {
    #[link(name = "CoreVideo", kind = "framework")]
    extern "C" {
        fn CVPixelBufferCreate(
            allocator: *const c_void,
            width: usize,
            height: usize,
            pixel_format_type: u32,
            pixel_buffer_attributes: *const c_void,
            pixel_buffer_out: *mut *mut c_void,
        ) -> i32;
        fn CVPixelBufferLockBaseAddress(pb: *mut c_void, flags: u64) -> i32;
        fn CVPixelBufferUnlockBaseAddress(pb: *mut c_void, flags: u64) -> i32;
        fn CVPixelBufferGetBaseAddressOfPlane(pb: *mut c_void, plane_index: usize) -> *mut u8;
        fn CVPixelBufferGetBytesPerRowOfPlane(pb: *mut c_void, plane_index: usize) -> usize;
        fn CVPixelBufferRelease(pb: *mut c_void);
    }

    const K_CV_PIXEL_FORMAT_420V: u32 = 0x3432_3076; // '420v' NV12
    let collected: Arc<Mutex<Vec<EncodedFrame>>> = Arc::new(Mutex::new(Vec::new()));
    let c2 = Arc::clone(&collected);
    let mut enc = VtH264Encoder::new_with_hardware(width, height, fps, allow_hw, move |f| {
        c2.lock().unwrap().push(f);
    })?;

    let mut pb: *mut c_void = ptr::null_mut();
    let st = unsafe {
        CVPixelBufferCreate(
            ptr::null(),
            width as usize,
            height as usize,
            K_CV_PIXEL_FORMAT_420V,
            ptr::null(),
            &mut pb,
        )
    };
    if st != 0 || pb.is_null() {
        return Err(CaptureError::VideoToolbox { status: st, context: "CVPixelBufferCreate" });
    }

    for idx in 0..frame_count {
        unsafe {
            CVPixelBufferLockBaseAddress(pb, 0);
            let y_ptr = CVPixelBufferGetBaseAddressOfPlane(pb, 0);
            let y_stride = CVPixelBufferGetBytesPerRowOfPlane(pb, 0);
            let uv_ptr = CVPixelBufferGetBaseAddressOfPlane(pb, 1);
            let uv_stride = CVPixelBufferGetBytesPerRowOfPlane(pb, 1);
            if !y_ptr.is_null() {
                for row in 0..(height as usize) {
                    let cy = (row * 10) / (height as usize);
                    let line = std::slice::from_raw_parts_mut(y_ptr.add(row * y_stride), width as usize);
                    for (col, px) in line.iter_mut().enumerate() {
                        let cx = (col * 16) / (width as usize);
                        *px = (((cx * 13 + cy * 29 + idx * 7) % 200) + 24) as u8;
                    }
                }
            }
            if !uv_ptr.is_null() {
                let uv_h = (height as usize) / 2;
                for row in 0..uv_h {
                    let line = std::slice::from_raw_parts_mut(uv_ptr.add(row * uv_stride), width as usize);
                    line.fill(128);
                }
            }
            CVPixelBufferUnlockBaseAddress(pb, 0);

            let ts = FrameTimestamps::now();
            enc.encode_pixel_buffer(pb, ts)?;
        }
    }
    enc.flush()?;
    unsafe {
        CVPixelBufferRelease(pb);
    }

    let frames = collected.lock().unwrap().clone();
    Ok(frames)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bungee_protocol::video::{
        annex_b_has_idr, compute_encoded_dimensions, parse_annex_b_sps,
    };

    #[test]
    fn real_videotoolbox_encodes_ultrawide_constrained_baseline_level31_with_inband_sps_and_timestamps() {
        let (w, h) = compute_encoded_dimensions(3840, 1080, 1280, 10.0).unwrap();
        assert_eq!((w, h), (1280, 360));

        let frames = encode_synthetic_fiducial_sequence(w, h, 10.0, 3).unwrap();
        assert_eq!(frames.len(), 3);
        assert!(frames[0].is_keyframe);
        assert!(annex_b_has_idr(&frames[0].annex_b));

        let sps = parse_annex_b_sps(&frames[0].annex_b)
            .expect("first IDR must contain in-band Annex-B SPS");
        assert!(
            sps.is_baseline_l31(),
            "expected Baseline L3.1 (profile_idc=66, level_idc<=31), got {sps:?}"
        );
        assert!(frames[0].timestamps.captured_ntp_ms > 1_700_000_000_000);
    }
}
