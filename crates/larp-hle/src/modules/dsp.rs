//! The console's audio DSP (`chad.dll`): streams that convolve blocks of
//! float samples with an impulse response (reverb), or run other block
//! transforms, on a coprocessor.
//!
//! A title connects once with a memory block for the DSP, activates
//! streams, and submits one command per block (gains, an input and an
//! output buffer). Activation hands back a status block whose second word is
//! the ticket of the last completed command and whose fourth is its result;
//! the title checks it one block later and treats a late command as an
//! overrun. Commands complete when submitted here.
//!
//! Mono 1024-sample convolution streams are computed on the CPU using
//! partitioned frequency-domain convolution with a 2048-point radix-2 FFT.
//! Unsupported stream kinds, channel counts, or block sizes output silence.
#![allow(non_snake_case)]
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::ffi::c_void;
use std::sync::atomic::{Ordering, fence};
use std::sync::{Mutex, OnceLock};

use super::xasync::E_INVALIDARG;
use super::xgameruntime::{HRESULT, S_OK};
use crate::{HleModule, hle_export};

const E_POINTER: HRESULT = 0x8000_4003_u32 as i32;
const E_OUTOFMEMORY: HRESULT = 0x8007_000E_u32 as i32;

const CONVOLUTION: u32 = 1;
/// Option bits that need a stereo stream, and one convolution refuses.
const STEREO_OPTIONS: u32 = 2 | 8;
const NOT_FOR_CONVOLUTION: u32 = 4;

const BLOCK_SIZE: usize = 1024;
const FFT_SIZE: usize = 2048;
const HALF_BINS: usize = 1024;
const FFT_LOG2: u32 = 11;
const IR_SENTINEL: u32 = 0xFFFF_ACE1;
const HALF_FFT: usize = FFT_SIZE / 2;
const HALF_FFT_LOG2: u32 = FFT_LOG2 - 1;
const REAL_IFFT_SCALE: f32 = 2.0 / (HALF_FFT as f32);
#[cfg(test)]
const IFFT_SCALE: f32 = 2.0 / (FFT_SIZE as f32);

/// Whether mono convolutions are computed (`LARP_DSP_CONVOLVE=0`: their outputs are silence,
/// as before the DSP was computed; the speakers in the world, TVs and phone calls, go quiet).
/// An idea from the Gimzzy build (GPL-3.0), against crackling sound.
fn convolve_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("LARP_DSP_CONVOLVE").is_none_or(|v| v != "0"))
}

/// What the computed convolutions are scaled by on top of the title's own gains
/// (`LARP_DSP_GAIN`, 0 to 4; default 1): below 1 for loud TVs and phone calls that clip.
fn dsp_gain() -> f32 {
    static GAIN: OnceLock<f32> = OnceLock::new();
    *GAIN.get_or_init(|| {
        std::env::var("LARP_DSP_GAIN")
            .ok()
            .and_then(|v| v.trim().parse::<f32>().ok())
            .filter(|g| g.is_finite())
            .map_or(1.0, |g| g.clamp(0.0, 4.0))
    })
}

#[derive(Clone, Copy, Default)]
struct Complex {
    re: f32,
    im: f32,
}

impl Complex {
    const ZERO: Self = Self { re: 0.0, im: 0.0 };

    #[inline]
    fn mul(self, rhs: Self) -> Self {
        Self {
            re: self.re * rhs.re - self.im * rhs.im,
            im: self.re * rhs.im + self.im * rhs.re,
        }
    }
}

struct FftPlan {
    bit_rev: [u16; HALF_FFT],
    fwd_twiddles: Vec<Complex>,
    inv_twiddles: Vec<Complex>,
    /// Real-FFT unpack/pack twiddles: `W_{2048}^k = cos(pi*k/1024) - i*sin(pi*k/1024)` for `k = 0..512`.
    real_twiddles: Vec<Complex>,
}

static FFT_PLAN: OnceLock<FftPlan> = OnceLock::new();

fn fft_plan() -> &'static FftPlan {
    FFT_PLAN.get_or_init(|| {
        let mut bit_rev = [0u16; HALF_FFT];
        let shift = u16::BITS - HALF_FFT_LOG2;
        for i in 0..HALF_FFT {
            bit_rev[i] = (i as u16).reverse_bits() >> shift;
        }
        let mut fwd_twiddles = Vec::with_capacity(HALF_FFT - 1);
        let mut inv_twiddles = Vec::with_capacity(HALF_FFT - 1);
        for stage in 0..HALF_FFT_LOG2 {
            let half = 1usize << stage;
            let len = (half << 1) as f64;
            for k in 0..half {
                let angle = 2.0 * std::f64::consts::PI * (k as f64) / len;
                let (sin, cos) = angle.sin_cos();
                fwd_twiddles.push(Complex { re: cos as f32, im: -sin as f32 });
                inv_twiddles.push(Complex { re: cos as f32, im: sin as f32 });
            }
        }
        let mut real_twiddles = Vec::with_capacity(HALF_FFT / 2);
        for k in 0..(HALF_FFT / 2) {
            let angle = std::f64::consts::PI * (k as f64) / (HALF_FFT as f64);
            let (sin, cos) = angle.sin_cos();
            real_twiddles.push(Complex { re: cos as f32, im: -sin as f32 });
        }
        FftPlan {
            bit_rev,
            fwd_twiddles,
            inv_twiddles,
            real_twiddles,
        }
    })
}

/// In-place radix-2 DIT complex FFT of length `HALF_FFT = 1024` (unnormalized).
fn fft_half(buf: &mut [Complex; HALF_FFT], inverse: bool) {
    let plan = fft_plan();
    for i in 0..HALF_FFT {
        let j = plan.bit_rev[i] as usize;
        if i < j {
            buf.swap(i, j);
        }
    }
    let twiddles_all = if inverse { &plan.inv_twiddles } else { &plan.fwd_twiddles };
    for stage in 0..HALF_FFT_LOG2 {
        let half = 1usize << stage;
        let step = half << 1;
        let twiddles = &twiddles_all[(half - 1)..(half - 1 + half)];
        for block_start in (0..HALF_FFT).step_by(step) {
            for k in 0..half {
                let i0 = block_start + k;
                let i1 = i0 + half;
                let t = buf[i1].mul(twiddles[k]);
                let u = buf[i0];
                buf[i0] = Complex { re: u.re + t.re, im: u.im + t.im };
                buf[i1] = Complex { re: u.re - t.re, im: u.im - t.im };
            }
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2", enable = "fma")]
unsafe fn complex_mac_avx2(
    acc_re: &mut [f32; HALF_BINS],
    acc_im: &mut [f32; HALF_BINS],
    x_re: &[f32],
    x_im: &[f32],
    ir_re: &[f32],
    ir_im: &[f32],
) {
    use std::arch::x86_64::*;
    debug_assert_eq!(HALF_BINS % 8, 0);
    let mut i = 0;
    while i < HALF_BINS {
        unsafe {
            let xr = _mm256_loadu_ps(x_re.as_ptr().add(i));
            let xi = _mm256_loadu_ps(x_im.as_ptr().add(i));
            let irr = _mm256_loadu_ps(ir_re.as_ptr().add(i));
            let iri = _mm256_loadu_ps(ir_im.as_ptr().add(i));
            let mut ar = _mm256_loadu_ps(acc_re.as_ptr().add(i));
            let mut ai = _mm256_loadu_ps(acc_im.as_ptr().add(i));
            ar = _mm256_fmadd_ps(xr, irr, ar);
            ar = _mm256_fnmadd_ps(xi, iri, ar);
            ai = _mm256_fmadd_ps(xr, iri, ai);
            ai = _mm256_fmadd_ps(xi, irr, ai);
            _mm256_storeu_ps(acc_re.as_mut_ptr().add(i), ar);
            _mm256_storeu_ps(acc_im.as_mut_ptr().add(i), ai);
        }
        i += 8;
    }
}

#[inline]
fn complex_mac_scalar(
    acc_re: &mut [f32; HALF_BINS],
    acc_im: &mut [f32; HALF_BINS],
    x_re: &[f32],
    x_im: &[f32],
    ir_re: &[f32],
    ir_im: &[f32],
) {
    for i in 0..HALF_BINS {
        let (xr, xi, irr, iri) = (x_re[i], x_im[i], ir_re[i], ir_im[i]);
        acc_re[i] += xr * irr - xi * iri;
        acc_im[i] += xr * iri + xi * irr;
    }
}

struct ConvolutionState {
    ir_re: Vec<f32>,
    ir_im: Vec<f32>,
    num_partitions: usize,
    ring_re: Vec<f32>,
    ring_im: Vec<f32>,
    ring_head: usize,
    fft_buf: Box<[Complex; HALF_FFT]>,
    acc_re: Box<[f32; HALF_BINS]>,
    acc_im: Box<[f32; HALF_BINS]>,
}

impl ConvolutionState {
    /// Parses a partitioned frequency-domain IR for mono 1024-sample convolution.
    fn from_desc(desc: &StreamDesc) -> Option<Self> {
        let (kind, frames, channels, ir_floats, ir) =
            (desc.kind, desc.frames, desc.channels, desc.ir_floats, desc.ir);
        if kind != CONVOLUTION || channels != 1 || frames != BLOCK_SIZE as u32 || ir.is_null() {
            return None;
        }
        let mut num_partitions = (ir_floats as usize) / FFT_SIZE;
        if num_partitions == 0 {
            return None;
        }
        // SAFETY: `ir` is non-null and the title provides at least `ir_floats` f32 values.
        let ir_slice = unsafe { std::slice::from_raw_parts(ir, num_partitions * FFT_SIZE) };
        if ir_slice[(num_partitions - 1) * FFT_SIZE].to_bits() == IR_SENTINEL {
            num_partitions -= 1;
        }
        if num_partitions == 0 {
            return None;
        }
        let total = num_partitions * HALF_BINS;
        let mut ir_re = Vec::with_capacity(total);
        let mut ir_im = Vec::with_capacity(total);
        for p in 0..num_partitions {
            let part = &ir_slice[p * FFT_SIZE..(p + 1) * FFT_SIZE];
            for b in 0..HALF_BINS {
                ir_re.push(part[2 * b]);
                ir_im.push(part[2 * b + 1]);
            }
        }
        Some(Self {
            ir_re,
            ir_im,
            num_partitions,
            ring_re: vec![0.0; total],
            ring_im: vec![0.0; total],
            ring_head: 0,
            fft_buf: Box::new([Complex::ZERO; HALF_FFT]),
            acc_re: Box::new([0.0; HALF_BINS]),
            acc_im: Box::new([0.0; HALF_BINS]),
        })
    }

    fn process(&mut self, input: &[f32], output: &mut [f32], gains: [f32; 2]) {
        // Pack 1024 real input samples (+ 1024 zeros) into 1024 complex samples: z[k] = x[2k] + i*x[2k+1].
        for k in 0..(BLOCK_SIZE / 2) {
            self.fft_buf[k] = Complex { re: input[2 * k], im: input[2 * k + 1] };
        }
        self.fft_buf[(BLOCK_SIZE / 2)..HALF_FFT].fill(Complex::ZERO);

        fft_half(&mut self.fft_buf, false);

        // Unpack the half-size complex FFT into bins 0..1024 of the 2048-point real FFT
        // directly into the current ring slot (split-complex SoA layout).
        let head = self.ring_head;
        let head_offset = head * HALF_BINS;
        let dst_re = &mut self.ring_re[head_offset..head_offset + HALF_BINS];
        let dst_im = &mut self.ring_im[head_offset..head_offset + HALF_BINS];
        let tw = &fft_plan().real_twiddles;

        dst_re[0] = self.fft_buf[0].re + self.fft_buf[0].im;
        dst_im[0] = 0.0;
        dst_re[HALF_FFT / 2] = self.fft_buf[HALF_FFT / 2].re;
        dst_im[HALF_FFT / 2] = -self.fft_buf[HALF_FFT / 2].im;
        for k in 1..(HALF_FFT / 2) {
            let z1 = self.fft_buf[k];
            let z2 = self.fft_buf[HALF_FFT - k];
            let e_re = 0.5 * (z1.re + z2.re);
            let e_im = 0.5 * (z1.im - z2.im);
            let o_re = 0.5 * (z1.im + z2.im);
            let o_im = 0.5 * (z2.re - z1.re);
            let w = tw[k];
            let t_re = w.re * o_re - w.im * o_im;
            let t_im = w.re * o_im + w.im * o_re;
            dst_re[k] = e_re + t_re;
            dst_im[k] = e_im + t_im;
            dst_re[HALF_FFT - k] = e_re - t_re;
            dst_im[HALF_FFT - k] = t_im - e_im;
        }

        let split = head_offset + HALF_BINS;
        let (ring_re_a, ring_re_b) = self.ring_re.split_at(split);
        let (ring_im_a, ring_im_b) = self.ring_im.split_at(split);
        let (ir_re_a, ir_re_b) = self.ir_re.split_at(split);
        let (ir_im_a, ir_im_b) = self.ir_im.split_at(split);

        self.acc_re.fill(0.0);
        self.acc_im.fill(0.0);

        #[cfg(target_arch = "x86_64")]
        let use_avx2 = is_x86_feature_detected!("avx2") && is_x86_feature_detected!("fma");

        for (x_re_s, x_im_s, ir_re_s, ir_im_s) in [
            (ring_re_a, ring_im_a, ir_re_a, ir_im_a),
            (ring_re_b, ring_im_b, ir_re_b, ir_im_b),
        ] {
            for (((xr, xi), irr), iri) in x_re_s
                .chunks_exact(HALF_BINS)
                .rev()
                .zip(x_im_s.chunks_exact(HALF_BINS).rev())
                .zip(ir_re_s.chunks_exact(HALF_BINS))
                .zip(ir_im_s.chunks_exact(HALF_BINS))
            {
                #[cfg(target_arch = "x86_64")]
                if use_avx2 {
                    // SAFETY: AVX2 and FMA verified above; slices have length HALF_BINS (1024).
                    unsafe { complex_mac_avx2(&mut self.acc_re, &mut self.acc_im, xr, xi, irr, iri) };
                    continue;
                }
                complex_mac_scalar(&mut self.acc_re, &mut self.acc_im, xr, xi, irr, iri);
            }
        }

        self.ring_head = if head + 1 == self.num_partitions { 0 } else { head + 1 };

        // Pack bins 0..1024 (with Nyquist bin 1024 = 0, conjugate-symmetric upper half)
        // into a 1024-point inverse complex FFT.
        self.fft_buf[0] = Complex { re: 0.5 * self.acc_re[0], im: 0.5 * self.acc_re[0] };
        self.fft_buf[HALF_FFT / 2] = Complex { re: self.acc_re[HALF_FFT / 2], im: -self.acc_im[HALF_FFT / 2] };
        for k in 1..(HALF_FFT / 2) {
            let (x1_re, x1_im) = (self.acc_re[k], self.acc_im[k]);
            let (x2_re, x2_im) = (self.acc_re[HALF_FFT - k], -self.acc_im[HALF_FFT - k]);
            let a_re = 0.5 * (x1_re + x2_re);
            let a_im = 0.5 * (x1_im + x2_im);
            let d_re = 0.5 * (x1_re - x2_re);
            let d_im = 0.5 * (x1_im - x2_im);
            // W_2048^{-k} = conj(tw[k]) = (w.re, -w.im), then multiply by i: i * (o_re + i*o_im) = (-o_im, o_re).
            let w = tw[k];
            let o_re = w.re * d_re + w.im * d_im;
            let o_im = w.re * d_im - w.im * d_re;
            let t_re = -o_im;
            let t_im = o_re;
            self.fft_buf[k] = Complex { re: a_re + t_re, im: a_im + t_im };
            self.fft_buf[HALF_FFT - k] = Complex { re: a_re - t_re, im: t_im - a_im };
        }

        fft_half(&mut self.fft_buf, true);

        // Overlap-save: take the second half (samples 1024..2048 -> complex slots 512..1024).
        let gain_start = gains[0];
        let gain_step = (gains[1] - gains[0]) / (BLOCK_SIZE as f32);
        for k in 0..(BLOCK_SIZE / 2) {
            let c = self.fft_buf[(HALF_FFT / 2) + k];
            let i0 = 2 * k;
            let g0 = gain_start + gain_step * (i0 as f32);
            let g1 = g0 + gain_step;
            output[i0] = c.re * REAL_IFFT_SCALE * g0;
            output[i0 + 1] = c.im * REAL_IFFT_SCALE * g1;
        }
    }
}

pub struct Dsp {
    max_streams: u32,
    active: Mutex<u32>,
}

/// What activation describes.
#[repr(C, packed)]
pub struct StreamDesc {
    kind: u32,
    options: u32,
    frames: u32,
    channels: u32,
    ir_floats: u32,
    ir: *const f32,
}

/// The status block a stream's owner polls.
#[repr(C)]
pub struct Status {
    submitted: u32,
    completed: u32,
    reserved: u32,
    result: HRESULT,
}

pub struct Stream {
    dsp: *mut Dsp,
    frames: u32,
    channels: u32,
    status: Box<Status>,
    convolution: Option<ConvolutionState>,
}

/// One block of work.
#[repr(C)]
pub struct Command {
    gains: [f32; 2],
    input: *const f32,
    output: *mut f32,
    reserved: u64,
}

pub extern "system" fn XDspConnectWithMaximumStreamLimit(
    base: *mut c_void,
    base_length: u32,
    ir_seconds: u32,
    max_streams: u32,
    max_channels: u32,
    out: *mut *mut Dsp,
) -> HRESULT {
    if base.is_null()
        || !(0x1_0000..=0x1F40_0000).contains(&base_length)
        || ir_seconds > 0x80
        || max_streams > 0x100
        || max_channels > 2
    {
        return E_INVALIDARG;
    }
    if out.is_null() {
        return E_POINTER;
    }
    tracing::debug!(
        base_length,
        ir_seconds,
        max_streams,
        max_channels,
        "audio DSP: connected"
    );
    let dsp = Box::new(Dsp {
        max_streams,
        active: Mutex::new(0),
    });
    // SAFETY: checked non-null.
    unsafe { out.write(Box::into_raw(dsp)) };
    S_OK
}

pub extern "system" fn XDspDisconnect(dsp: *mut Dsp) -> HRESULT {
    if dsp.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: made by `XDspConnectWithMaximumStreamLimit`; disconnected
    // once, after its streams.
    drop(unsafe { Box::from_raw(dsp) });
    S_OK
}

fn valid(desc: &StreamDesc) -> bool {
    let (kind, options, frames, channels) = (desc.kind, desc.options, desc.frames, desc.channels);
    let shape = if kind == CONVOLUTION {
        (1..=2).contains(&channels)
            && matches!(frames, 0x200 | 0x400)
            && options & NOT_FOR_CONVOLUTION == 0
    } else {
        channels == 1 && matches!(frames, 0x200 | 0x400 | 0x800)
    };
    shape && (options & STEREO_OPTIONS == 0 || channels == 2)
}

pub extern "system" fn XDspActivate(
    dsp: *mut Dsp,
    desc: *const StreamDesc,
    status: *mut *const Status,
    stream: *mut *mut Stream,
) -> HRESULT {
    if status.is_null() || stream.is_null() {
        return E_POINTER;
    }
    if dsp.is_null() || desc.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: checked non-null; the title passes its description.
    let desc = unsafe { &*desc };
    if !valid(desc) {
        return E_INVALIDARG;
    }
    let (kind, options, frames, channels) = (desc.kind, desc.options, desc.frames, desc.channels);
    tracing::trace!(
        kind,
        options,
        frames,
        channels,
        "audio DSP stream: activated"
    );
    {
        // SAFETY: a connection from `XDspConnectWithMaximumStreamLimit`.
        let dsp = unsafe { &*dsp };
        let mut active = dsp.active.lock().unwrap_or_else(|e| e.into_inner());
        if *active >= dsp.max_streams {
            return E_OUTOFMEMORY;
        }
        *active += 1;
    }
    let new = Box::new(Stream {
        dsp,
        frames: desc.frames,
        channels: desc.channels,
        status: Box::new(Status {
            submitted: 0,
            completed: 0,
            reserved: 0,
            result: S_OK,
        }),
        convolution: ConvolutionState::from_desc(desc),
    });
    // SAFETY: checked non-null.
    unsafe {
        status.write(&*new.status);
        stream.write(Box::into_raw(new));
    }
    S_OK
}

pub extern "system" fn XDspDeactivate(stream: *mut Stream) -> HRESULT {
    if stream.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: made by `XDspActivate`; deactivated once.
    let stream = unsafe { Box::from_raw(stream) };
    // SAFETY: the connection outlives its streams.
    let dsp = unsafe { &*stream.dsp };
    *dsp.active.lock().unwrap_or_else(|e| e.into_inner()) -= 1;
    S_OK
}

/// Processes one block and publishes completion: mono 1024-sample convolution
/// runs on the CPU; unsupported modes write silence.
pub extern "system" fn XDspSubmitCommand(
    stream: *mut Stream,
    command: *const Command,
    ticket: *mut u32,
) -> HRESULT {
    if stream.is_null() || command.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: a stream from `XDspActivate`, the title's command.
    let (stream, command) = unsafe { (&mut *stream, &*command) };
    if !command.output.is_null() {
        if let Some(conv) = stream.convolution.as_mut()
            && !command.input.is_null()
            && convolve_on()
        {
            // SAFETY: mono 1024-sample convolution stream; title provides one
            // `BLOCK_SIZE` input block and one `BLOCK_SIZE` output block.
            let (input, output) = unsafe {
                (
                    std::slice::from_raw_parts(command.input, BLOCK_SIZE),
                    std::slice::from_raw_parts_mut(command.output, BLOCK_SIZE),
                )
            };
            let gain = dsp_gain();
            conv.process(input, output, command.gains.map(|g| g * gain));
        } else {
            let samples = (stream.frames * stream.channels) as usize;
            // SAFETY: the title's output buffer holds one block of the stream.
            unsafe { std::ptr::write_bytes(command.output, 0, samples) };
        }
    }
    let status = &mut *stream.status;
    let next = status.submitted.wrapping_add(1);
    // SAFETY: the status block is read by title code on other threads; the
    // release fence ensures output samples are visible before `completed`.
    unsafe {
        std::ptr::write_volatile(&mut status.submitted, next);
        std::ptr::write_volatile(&mut status.result, S_OK);
        fence(Ordering::Release);
        std::ptr::write_volatile(&mut status.completed, next);
    }
    if !ticket.is_null() {
        // SAFETY: optional out parameter.
        unsafe { ticket.write(next) };
    }
    S_OK
}

pub(crate) fn module() -> HleModule {
    HleModule {
        name: "dsp",
        dlls: &["chad.dll"],
        exports: vec![
            hle_export!(XDspConnectWithMaximumStreamLimit),
            hle_export!(XDspDisconnect),
            hle_export!(XDspActivate),
            hle_export!(XDspDeactivate),
            hle_export!(XDspSubmitCommand),
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_desc(kind: u32, frames: u32, channels: u32, ir: &[f32]) -> StreamDesc {
        StreamDesc {
            kind,
            options: 0,
            frames,
            channels,
            ir_floats: ir.len() as u32,
            ir: if ir.is_empty() {
                std::ptr::null()
            } else {
                ir.as_ptr()
            },
        }
    }

    #[test]
    fn convolution_bin_scale_and_gain_ramp() {
        let mut ir = vec![0.0f32; FFT_SIZE];
        ir[2 * 4] = 1.0;

        let desc = make_desc(CONVOLUTION, BLOCK_SIZE as u32, 1, &ir);
        let mut conv = ConvolutionState::from_desc(&desc).expect("mono 1024 convolution");

        let mut input = vec![0.0f32; BLOCK_SIZE];
        input[0] = 1.0;
        let mut output = vec![0.0f32; BLOCK_SIZE];

        conv.process(&input, &mut output, [0.25, 0.75]);

        for (i, &sample) in output.iter().enumerate() {
            let n = (BLOCK_SIZE + i) as f32;
            let gain = 0.25 + 0.5 * (i as f32 / BLOCK_SIZE as f32);
            let expected =
                2.0 * (2.0 * std::f32::consts::PI * 4.0 * n / FFT_SIZE as f32).cos()
                    * IFFT_SCALE
                    * gain;
            assert!(
                (sample - expected).abs() < 1e-5,
                "sample {i}: got {sample}, expected {expected}"
            );
        }
    }

    #[test]
    fn ir_sentinel_skips_final_partition() {
        let mut ir = vec![0.0f32; 2 * FFT_SIZE];
        ir[FFT_SIZE] = f32::from_bits(IR_SENTINEL);
        ir[FFT_SIZE + 2 * 4] = 1.0;

        let desc = make_desc(CONVOLUTION, BLOCK_SIZE as u32, 1, &ir);
        let mut conv = ConvolutionState::from_desc(&desc).expect("1 valid partition remains");
        assert_eq!(conv.num_partitions, 1);

        let mut impulse = vec![0.0f32; BLOCK_SIZE];
        impulse[0] = 1.0;
        let zeros = vec![0.0f32; BLOCK_SIZE];
        let mut output = vec![1.0f32; BLOCK_SIZE];

        conv.process(&impulse, &mut output, [1.0, 1.0]);
        assert!(output.iter().all(|&s| s.abs() < 1e-6));

        conv.process(&zeros, &mut output, [1.0, 1.0]);
        assert!(output.iter().all(|&s| s.abs() < 1e-6));

        let mut only_sentinel = vec![0.0f32; FFT_SIZE];
        only_sentinel[0] = f32::from_bits(IR_SENTINEL);
        let empty_desc = make_desc(CONVOLUTION, BLOCK_SIZE as u32, 1, &only_sentinel);
        assert!(ConvolutionState::from_desc(&empty_desc).is_none());
    }

    #[test]
    fn spectrum_ring_delays_by_partition() {
        let mut ir = vec![0.0f32; 2 * FFT_SIZE];
        ir[FFT_SIZE + 2 * 4] = 1.0;

        let desc = make_desc(CONVOLUTION, BLOCK_SIZE as u32, 1, &ir);
        let mut conv = ConvolutionState::from_desc(&desc).expect("2-partition convolution");

        let mut impulse = vec![0.0f32; BLOCK_SIZE];
        impulse[0] = 1.0;
        let zeros = vec![0.0f32; BLOCK_SIZE];
        let mut output = vec![0.0f32; BLOCK_SIZE];

        conv.process(&impulse, &mut output, [1.0, 1.0]);
        assert!(output.iter().all(|&s| s.abs() < 1e-6));

        conv.process(&zeros, &mut output, [1.0, 1.0]);
        for (i, &sample) in output.iter().enumerate() {
            let n = (BLOCK_SIZE + i) as f32;
            let expected =
                2.0 * (2.0 * std::f32::consts::PI * 4.0 * n / FFT_SIZE as f32).cos() * IFFT_SCALE;
            assert!(
                (sample - expected).abs() < 1e-5,
                "delayed sample {i}: got {sample}, expected {expected}"
            );
        }

        conv.process(&zeros, &mut output, [1.0, 1.0]);
        assert!(output.iter().all(|&s| s.abs() < 1e-6));
    }

    #[test]
    fn unsupported_modes_output_silence_and_publish_completion() {
        let mut dsp_mem = vec![0u8; 0x1_0000];
        let mut dsp = std::ptr::null_mut();
        let hr = XDspConnectWithMaximumStreamLimit(
            dsp_mem.as_mut_ptr().cast(),
            dsp_mem.len() as u32,
            1,
            4,
            2,
            &mut dsp,
        );
        assert_eq!(hr, S_OK);
        assert!(!dsp.is_null());

        for (kind, channels) in [(CONVOLUTION, 2), (2, 1)] {
            let desc = make_desc(kind, BLOCK_SIZE as u32, channels, &[]);
            let mut status_ptr = std::ptr::null();
            let mut stream = std::ptr::null_mut();
            assert_eq!(
                XDspActivate(dsp, &desc, &mut status_ptr, &mut stream),
                S_OK
            );
            assert!(!status_ptr.is_null());
            assert!(!stream.is_null());

            let samples = BLOCK_SIZE * channels as usize;
            let input = vec![1.0f32; samples];
            let mut output = vec![1.0f32; samples];
            let cmd = Command {
                gains: [1.0, 1.0],
                input: input.as_ptr(),
                output: output.as_mut_ptr(),
                reserved: 0,
            };
            let mut ticket = 0u32;
            assert_eq!(XDspSubmitCommand(stream, &cmd, &mut ticket), S_OK);
            assert_eq!(ticket, 1);
            assert!(output.iter().all(|&s| s == 0.0));

            // SAFETY: `status_ptr` points to the stream's live status block until deactivation.
            let status = unsafe { &*status_ptr };
            assert_eq!(status.submitted, 1);
            assert_eq!(status.completed, 1);
            assert_eq!(status.result, S_OK);

            assert_eq!(XDspDeactivate(stream), S_OK);
        }

        assert_eq!(XDspDisconnect(dsp), S_OK);
    }
}
