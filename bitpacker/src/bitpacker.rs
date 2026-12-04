use std::io;
use std::ops::{Range, RangeInclusive};

use bitpacking::{BitPacker as ExternalBitPackerTrait, BitPacker1x};

pub struct BitPacker {
    mini_buffer: u64,
    mini_buffer_written: usize,
}

impl Default for BitPacker {
    fn default() -> Self {
        BitPacker::new()
    }
}
impl BitPacker {
    pub fn new() -> BitPacker {
        BitPacker {
            mini_buffer: 0u64,
            mini_buffer_written: 0,
        }
    }

    #[inline]
    pub fn write<TWrite: io::Write + ?Sized>(
        &mut self,
        val: u64,
        num_bits: u8,
        output: &mut TWrite,
    ) -> io::Result<()> {
        let num_bits = num_bits as usize;
        if self.mini_buffer_written + num_bits > 64 {
            self.mini_buffer |= val.wrapping_shl(self.mini_buffer_written as u32);
            output.write_all(self.mini_buffer.to_le_bytes().as_ref())?;
            self.mini_buffer = val.wrapping_shr((64 - self.mini_buffer_written) as u32);
            self.mini_buffer_written = self.mini_buffer_written + num_bits - 64;
        } else {
            self.mini_buffer |= val << self.mini_buffer_written;
            self.mini_buffer_written += num_bits;
            if self.mini_buffer_written == 64 {
                output.write_all(self.mini_buffer.to_le_bytes().as_ref())?;
                self.mini_buffer_written = 0;
                self.mini_buffer = 0u64;
            }
        }
        Ok(())
    }

    pub fn flush<TWrite: io::Write + ?Sized>(&mut self, output: &mut TWrite) -> io::Result<()> {
        if self.mini_buffer_written > 0 {
            let num_bytes = self.mini_buffer_written.div_ceil(8);
            let bytes = self.mini_buffer.to_le_bytes();
            output.write_all(&bytes[..num_bytes])?;
            self.mini_buffer_written = 0;
            self.mini_buffer = 0;
        }
        Ok(())
    }

    pub fn close<TWrite: io::Write + ?Sized>(&mut self, output: &mut TWrite) -> io::Result<()> {
        self.flush(output)?;
        Ok(())
    }
}

#[derive(Clone, Debug, Default, Copy)]
pub struct BitUnpacker {
    num_bits: usize,
    mask: u64,
}

impl BitUnpacker {
    /// Creates a bit unpacker, that assumes the same bitwidth for all values.
    ///
    /// The bitunpacker works by doing an unaligned read of 8 bytes.
    /// For this reason, values of `num_bits` between
    /// [57..63] are forbidden.
    #[inline]
    pub fn new(num_bits: u8) -> BitUnpacker {
        assert!(num_bits <= 7 * 8 || num_bits == 64);
        let mask: u64 = if num_bits == 64 {
            !0u64
        } else {
            (1u64 << num_bits) - 1u64
        };
        BitUnpacker {
            num_bits: usize::from(num_bits),
            mask,
        }
    }

    pub fn bit_width(&self) -> u8 {
        self.num_bits as u8
    }

    #[inline]
    pub fn get(&self, idx: u32, data: &[u8]) -> u64 {
        let addr_in_bits = idx as usize * self.num_bits;
        let addr = addr_in_bits >> 3;
        if addr + 8 > data.len() {
            if self.num_bits == 0 {
                return 0;
            }
            let bit_shift = addr_in_bits & 7;
            return Self::get_slow_path(self.mask, addr, bit_shift as u32, data);
        }
        let bit_shift = addr_in_bits & 7;
        let bytes: [u8; 8] = (&data[addr..addr + 8]).try_into().unwrap();
        let val_unshifted_unmasked: u64 = u64::from_le_bytes(bytes);
        let val_shifted = val_unshifted_unmasked >> bit_shift;
        val_shifted & self.mask
    }

    #[cold]
    #[inline(never)]
    fn get_pair_slow_path(&self, idx: u32, data: &[u8]) -> (u64, u64) {
        (self.get(idx, data), self.get(idx + 1, data))
    }

    /// Reads two consecutive bit-packed values at `idx` and `idx + 1`.
    #[inline(always)]
    pub fn get_pair(&self, idx: u32, data: &[u8]) -> (u64, u64) {
        let addr_in_bits = idx as usize * self.num_bits;
        let addr = addr_in_bits >> 3;
        // Two consecutive values fit in a single 8-byte load when `num_bits <= 28`
        // (`7 + 2 * 28 = 63 <= 64` bits).
        if self.num_bits <= 28 && addr + 8 <= data.len() {
            let bit_shift = addr_in_bits & 7;
            let bytes: [u8; 8] = (&data[addr..addr + 8]).try_into().unwrap();
            let shifted = u64::from_le_bytes(bytes) >> bit_shift;
            let first = shifted & self.mask;
            let second = (shifted >> self.num_bits) & self.mask;
            return (first, second);
        }
        self.get_pair_slow_path(idx, data)
    }

    /// Decodes consecutive values into `output`.
    ///
    /// Panics if the requested bits are outside `data`.
    #[inline(always)]
    pub fn get_range(&self, start_idx: u32, data: &[u8], output: &mut [u64]) {
        if output.is_empty() {
            return;
        }
        if self.num_bits == 0 {
            output.fill(0);
            return;
        }
        // The bound computations are done in u64, so they cannot overflow on 32-bit targets:
        // `(u32::MAX + output.len()) * 64` fits in a u64. On 64-bit targets, this is the same
        // code as with usize.
        let end_bit: u64 = (start_idx as u64 + output.len() as u64) * self.num_bits as u64;
        debug_assert!(
            end_bit.div_ceil(8) <= data.len() as u64,
            "Requested range is out of bounds"
        );
        let start_idx = start_idx as usize;

        #[cfg(all(target_arch = "x86_64", not(target_feature = "avx2")))]
        {
            if has_avx2() {
                // SAFETY: AVX2 availability verified above.
                unsafe {
                    self.get_range_avx2(start_idx, data, output);
                }
                return;
            }
        }
        self.get_range_dispatch(start_idx, data, output);
    }

    #[cfg(all(target_arch = "x86_64", not(target_feature = "avx2")))]
    #[target_feature(enable = "avx2")]
    unsafe fn get_range_avx2(&self, start_idx: usize, data: &[u8], output: &mut [u64]) {
        self.get_range_dispatch_all(start_idx, data, output);
    }

    /// Dispatches byte-aligned and small widths inline (constant-folded in
    /// `BitpackedReader<const NUM_BITS>`), and routes wider bit widths through a
    /// non-inlined helper to avoid code bloat in dynamic callers.
    #[inline(always)]
    fn get_range_dispatch(&self, start_idx: usize, data: &[u8], output: &mut [u64]) {
        match self.num_bits {
            8 => unpack_bytes::<1>(start_idx, data, output),
            16 => unpack_bytes::<2>(start_idx, data, output),
            32 => unpack_bytes::<4>(start_idx, data, output),
            64 => unpack_bytes::<8>(start_idx, data, output),
            1..=7 => self.unpack_1_7(start_idx, data, output),
            9..=14 => self.unpack_9_14(start_idx, data, output),
            _ => self.get_range_wide(start_idx, data, output),
        }
    }

    #[cfg(all(target_arch = "x86_64", not(target_feature = "avx2")))]
    #[inline(always)]
    fn get_range_dispatch_all(&self, start_idx: usize, data: &[u8], output: &mut [u64]) {
        macro_rules! dispatch_const {
            ($($bw:literal),+) => {
                match self.num_bits {
                    8 => unpack_bytes::<1>(start_idx, data, output),
                    16 => unpack_bytes::<2>(start_idx, data, output),
                    32 => unpack_bytes::<4>(start_idx, data, output),
                    64 => unpack_bytes::<8>(start_idx, data, output),
                    $($bw => unpack_const_width::<$bw>(start_idx, data, output),)+
                    _ => self.unpack_scalar(start_idx, data, output),
                }
            };
        }
        dispatch_const!(
            1, 2, 3, 4, 5, 6, 7, 9, 10, 11, 12, 13, 14, 15, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26,
            27, 28, 29, 30, 31, 33, 34, 35, 36, 37, 38, 39, 40, 41, 42, 43, 44, 45, 46, 47, 48, 49,
            50, 51, 52, 53, 54, 55, 56
        );
    }

    #[inline(never)]
    fn get_range_wide(&self, start_idx: usize, data: &[u8], output: &mut [u64]) {
        macro_rules! dispatch_wide {
            ($($bw:literal),+) => {
                match self.num_bits {
                    $($bw => unpack_wide_const::<$bw>(start_idx, data, output),)+
                    _ => self.unpack_scalar(start_idx, data, output),
                }
            };
        }
        dispatch_wide!(
            15, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31, 33, 34, 35, 36, 37, 38,
            39, 40, 41, 42, 43, 44, 45, 46, 47, 48, 49, 50, 51, 52, 53, 54, 55, 56
        );
    }

    #[cold]
    #[inline(never)]
    fn unpack_scalar(&self, start_idx: usize, data: &[u8], output: &mut [u64]) {
        for (offset, out) in output.iter_mut().enumerate() {
            *out = self.get((start_idx + offset) as u32, data);
        }
    }

    #[inline(always)]
    fn unpack_1_7(&self, start_idx: usize, data: &[u8], output: &mut [u64]) {
        let safe_len = safe_load_len(start_idx, self.num_bits, data.len(), output.len());
        let (fast_out, tail) = output.split_at_mut(safe_len);
        let mut bit_addr = start_idx * self.num_bits;
        let (chunks, remainder) = fast_out.as_chunks_mut::<8>();
        // On x86_64 AVX2, hoisting the zero bit-offset lets LLVM emit direct memory
        // `vpbroadcastq` + `vpsrlvq`. On aarch64, keeping `load` in a GPR emits scalar
        // `ubfx` + `stp x`, avoiding a 128-bit NEON store-to-64-bit-load forwarding stall
        // on 64-element aggregation buffers.
        #[cfg(target_arch = "x86_64")]
        if bit_addr & 7 == 0 {
            for chunk in chunks {
                // SAFETY: `safe_load_len` guarantees 8 bytes fit in `data`.
                let packed = unsafe { load_u64_le(data, bit_addr >> 3) };
                for (i, out) in chunk.iter_mut().enumerate() {
                    *out = (packed >> (i * self.num_bits)) & self.mask;
                }
                bit_addr += 8 * self.num_bits;
            }
            for out in remainder {
                // SAFETY: `safe_load_len` guarantees 8 bytes fit in `data`.
                *out = unsafe { load_shifted(data, bit_addr) } & self.mask;
                bit_addr += self.num_bits;
            }
            if !tail.is_empty() {
                self.unpack_scalar(start_idx + safe_len, data, tail);
            }
            return;
        }
        for chunk in chunks {
            // SAFETY: `safe_load_len` guarantees 8 bytes fit in `data`.
            let packed = unsafe { load_shifted(data, bit_addr) };
            for (i, out) in chunk.iter_mut().enumerate() {
                *out = (packed >> (i * self.num_bits)) & self.mask;
            }
            bit_addr += 8 * self.num_bits;
        }
        for out in remainder {
            // SAFETY: `safe_load_len` guarantees 8 bytes fit in `data`.
            *out = unsafe { load_shifted(data, bit_addr) } & self.mask;
            bit_addr += self.num_bits;
        }
        if !tail.is_empty() {
            self.unpack_scalar(start_idx + safe_len, data, tail);
        }
    }

    #[inline(always)]
    fn unpack_9_14(&self, start_idx: usize, data: &[u8], output: &mut [u64]) {
        let safe_len = safe_load_len(start_idx, self.num_bits, data.len(), output.len());
        let (fast_out, tail) = output.split_at_mut(safe_len);
        let mut bit_addr = start_idx * self.num_bits;
        let (chunks, remainder) = fast_out.as_chunks_mut::<4>();
        for chunk in chunks {
            // SAFETY: `safe_load_len` guarantees 8 bytes fit in `data`.
            let packed = unsafe { load_shifted(data, bit_addr) };
            for (i, out) in chunk.iter_mut().enumerate() {
                *out = (packed >> (i * self.num_bits)) & self.mask;
            }
            bit_addr += 4 * self.num_bits;
        }
        for out in remainder {
            // SAFETY: `safe_load_len` guarantees 8 bytes fit in `data`.
            *out = unsafe { load_shifted(data, bit_addr) } & self.mask;
            bit_addr += self.num_bits;
        }
        if !tail.is_empty() {
            self.unpack_scalar(start_idx + safe_len, data, tail);
        }
    }

    // Pass the mask by value so specialized callers don't need to materialize a
    // temporary BitUnpacker on the stack just to pass &self to this non-inlined helper.
    #[inline(never)]
    fn get_slow_path(mask: u64, addr: usize, bit_shift: u32, data: &[u8]) -> u64 {
        let mut bytes: [u8; 8] = [0u8; 8];
        let available_bytes = data.len() - addr;
        // This function is meant to only be called if we did not have 8 bytes to load.
        debug_assert!(available_bytes < 8);
        bytes[..available_bytes].copy_from_slice(&data[addr..]);
        let val_unshifted_unmasked: u64 = u64::from_le_bytes(bytes);
        let val_shifted = val_unshifted_unmasked >> bit_shift;
        val_shifted & mask
    }

    // Decodes the range of bitpacked `u32` values with idx
    // in [start_idx, start_idx + output.len()).
    //
    // #Panics
    //
    // This methods panics if `num_bits` is > 32.
    fn get_batch_u32s(&self, start_idx: u32, data: &[u8], output: &mut [u32]) {
        assert!(
            self.bit_width() <= 32,
            "Bitwidth must be <= 32 to use this method."
        );

        let end_idx: u32 = start_idx + output.len() as u32;

        // We use `usize` here to avoid overflow issues.
        let end_bit_read = (end_idx as usize) * self.num_bits;
        let end_byte_read = end_bit_read.div_ceil(8);
        assert!(
            end_byte_read <= data.len(),
            "Requested index is out of bounds."
        );

        // Simple slow implementation of get_batch_u32s, to deal with our ramps.
        let get_batch_ramp = |start_idx: u32, output: &mut [u32]| {
            for (out, idx) in output.iter_mut().zip(start_idx..) {
                *out = self.get(idx, data) as u32;
            }
        };

        // We use an unrolled routine to decode 32 values at once.
        // We therefore decompose our range of values to decode into three ranges:
        // - Entrance ramp: [start_idx, fast_track_start) (up to 31 values)
        // - Highway: [fast_track_start, fast_track_end) (a length multiple of 32s)
        // - Exit ramp: [fast_track_end, start_idx + output.len()) (up to 31 values)

        // We want the start of the fast track to start align with bytes.
        // A sufficient condition is to start with an idx that is a multiple of 8,
        // so highway start is the closest multiple of 8 that is >= start_idx.
        let entrance_ramp_len: u32 = 8 - (start_idx % 8) % 8;

        let highway_start: u32 = start_idx + entrance_ramp_len;

        if highway_start + (BitPacker1x::BLOCK_LEN as u32) > end_idx {
            // We don't have enough values to have even a single block of highway.
            // Let's just supply the values the simple way.
            get_batch_ramp(start_idx, output);
            return;
        }

        let num_blocks: usize = (end_idx - highway_start) as usize / BitPacker1x::BLOCK_LEN;

        // Entrance ramp
        get_batch_ramp(start_idx, &mut output[..entrance_ramp_len as usize]);

        // Highway
        let mut offset = (highway_start as usize * self.num_bits) / 8;
        let mut output_cursor = (highway_start - start_idx) as usize;
        for _ in 0..num_blocks {
            offset += BitPacker1x.decompress(
                &data[offset..],
                &mut output[output_cursor..],
                self.num_bits as u8,
            );
            output_cursor += 32;
        }

        // Exit ramp
        let highway_end: u32 = highway_start + (num_blocks * BitPacker1x::BLOCK_LEN) as u32;
        get_batch_ramp(highway_end, &mut output[output_cursor..]);
    }

    pub fn get_ids_for_value_range(
        &self,
        range: RangeInclusive<u64>,
        id_range: Range<u32>,
        data: &[u8],
        positions: &mut Vec<u32>,
    ) {
        if self.bit_width() > 32 {
            self.get_ids_for_value_range_slow(range, id_range, data, positions)
        } else {
            if *range.start() > u32::MAX as u64 {
                positions.clear();
                return;
            }
            let range_u32 = (*range.start() as u32)..=(*range.end()).min(u32::MAX as u64) as u32;
            self.get_ids_for_value_range_fast(range_u32, id_range, data, positions)
        }
    }

    fn get_ids_for_value_range_slow(
        &self,
        range: RangeInclusive<u64>,
        id_range: Range<u32>,
        data: &[u8],
        positions: &mut Vec<u32>,
    ) {
        positions.clear();
        for i in id_range {
            // If we cared we could make this branchless, but the slow implementation should rarely
            // kick in.
            let val = self.get(i, data);
            if range.contains(&val) {
                positions.push(i);
            }
        }
    }

    fn get_ids_for_value_range_fast(
        &self,
        value_range: RangeInclusive<u32>,
        id_range: Range<u32>,
        data: &[u8],
        positions: &mut Vec<u32>,
    ) {
        positions.resize(id_range.len(), 0u32);
        self.get_batch_u32s(id_range.start, data, positions);
        crate::filter_vec::filter_vec_in_place(value_range, id_range.start, positions)
    }
}

/// Number of leading elements in `output` whose 8-byte unaligned load at
/// `(bit_addr >> 3)` stays within `data`.
#[inline(always)]
fn safe_load_len(start_idx: usize, num_bits: usize, data_len: usize, output_len: usize) -> usize {
    let last_bit_addr = (start_idx as u64 + output_len as u64 - 1) * num_bits as u64;
    if (last_bit_addr >> 3) + 8 <= data_len as u64 {
        return output_len;
    }
    safe_load_len_slow(start_idx, num_bits, data_len, output_len)
}

#[cold]
#[inline(never)]
fn safe_load_len_slow(
    start_idx: usize,
    num_bits: usize,
    data_len: usize,
    output_len: usize,
) -> usize {
    if data_len < 8 {
        return 0;
    }
    let max_bit = ((data_len - 8) as u64) * 8 + 7;
    let first_bit = start_idx as u64 * num_bits as u64;
    if first_bit > max_bit {
        return 0;
    }
    (((max_bit - first_bit) / num_bits as u64) as usize + 1).min(output_len)
}

/// # Safety
/// Eight bytes starting at `byte_off` must fit in `data`.
#[inline(always)]
unsafe fn load_u64_le(data: &[u8], byte_off: usize) -> u64 {
    // SAFETY: caller guarantees 8 bytes at `byte_off` fit in `data`.
    u64::from_le(unsafe { data.as_ptr().add(byte_off).cast::<u64>().read_unaligned() })
}

/// # Safety
/// Eight bytes starting at `bit_addr >> 3` must fit in `data`.
#[inline(always)]
unsafe fn load_shifted(data: &[u8], bit_addr: usize) -> u64 {
    // SAFETY: caller guarantees 8 bytes at `bit_addr >> 3` fit in `data`.
    unsafe { load_u64_le(data, bit_addr >> 3) >> (bit_addr & 7) }
}

#[inline(always)]
fn unpack_bytes<const BYTES: usize>(start_idx: usize, data: &[u8], output: &mut [u64]) {
    let src = &data[start_idx * BYTES..(start_idx + output.len()) * BYTES];
    match BYTES {
        1 => {
            for (dst, &b) in output.iter_mut().zip(src) {
                *dst = u64::from(b);
            }
        }
        2 => {
            let (chunks, _) = src.as_chunks::<2>();
            for (dst, &c) in output.iter_mut().zip(chunks) {
                *dst = u64::from(u16::from_le_bytes(c));
            }
        }
        4 => {
            let (chunks, _) = src.as_chunks::<4>();
            for (dst, &c) in output.iter_mut().zip(chunks) {
                *dst = u64::from(u32::from_le_bytes(c));
            }
        }
        8 => {
            let (chunks, _) = src.as_chunks::<8>();
            for (dst, &c) in output.iter_mut().zip(chunks) {
                *dst = u64::from_le_bytes(c);
            }
        }
        _ => unreachable!(),
    }
}

#[cfg(all(target_arch = "x86_64", not(target_feature = "avx2")))]
#[inline(always)]
fn unpack_const_width<const BW: usize>(start_idx: usize, data: &[u8], output: &mut [u64]) {
    let unpacker = BitUnpacker::new(BW as u8);
    if BW <= 7 {
        unpacker.unpack_1_7(start_idx, data, output);
    } else if BW <= 14 {
        unpacker.unpack_9_14(start_idx, data, output);
    } else {
        unpack_wide_const::<BW>(start_idx, data, output);
    }
}

/// Minimum `k in 0..8` such that `(start_idx + k) * num_bits` is byte-aligned.
#[inline(always)]
fn align_to_byte(num_bits: usize, start_idx: usize) -> usize {
    let b = (start_idx * num_bits) & 7;
    if b == 0 {
        return 0;
    }
    let tz = num_bits.trailing_zeros();
    let step = 1usize << tz;
    let odd = num_bits >> tz;
    let inv = odd.wrapping_mul(odd.wrapping_mul(odd));
    ((8 - b) >> tz).wrapping_mul(inv) & ((8 / step) - 1)
}

#[inline(always)]
fn unpack_wide_const<const BW: usize>(start_idx: usize, data: &[u8], output: &mut [u64]) {
    let unpacker = BitUnpacker::new(BW as u8);
    let mask = unpacker.mask;
    let head = align_to_byte(BW, start_idx).min(output.len());
    if head > 0 {
        unpacker.unpack_scalar(start_idx, data, &mut output[..head]);
    }
    let idx = start_idx + head;
    let rem = &mut output[head..];
    if rem.is_empty() {
        return;
    }
    let start_byte = (idx * BW) >> 3;
    let read_span = ((7 * BW) >> 3) + 8;
    let avail = data.len().saturating_sub(start_byte);
    let max_chunks = rem.len() / 8;
    let safe_chunks = if max_chunks == 0 || avail < read_span {
        0
    } else if (max_chunks - 1) * BW + read_span <= avail {
        max_chunks
    } else {
        (avail - read_span) / BW + 1
    };
    let mut off = start_byte;
    let (chunks, _) = rem[..safe_chunks * 8].as_chunks_mut::<8>();
    for chunk in chunks {
        for (i, out) in chunk.iter_mut().enumerate() {
            let bit = i * BW;
            let byte = off + (bit >> 3);
            let shift = (bit & 7) as u32;
            // SAFETY: `safe_chunks` guarantees `off + ((7 * BW) >> 3) + 8 <= data.len()`.
            let v = unsafe { load_u64_le(data, byte) };
            *out = (v >> shift) & mask;
        }
        off += BW;
    }
    let done = safe_chunks * 8;
    if done < rem.len() {
        unpacker.unpack_scalar(idx + done, data, &mut rem[done..]);
    }
}

#[cfg(all(target_arch = "x86_64", not(target_feature = "avx2")))]
#[inline]
fn has_avx2() -> bool {
    use std::sync::atomic::{AtomicU8, Ordering};
    // 0 = uninitialized, 1 = no, 2 = yes
    static STATE: AtomicU8 = AtomicU8::new(0);
    match STATE.load(Ordering::Relaxed) {
        2 => true,
        1 => false,
        _ => {
            let detected = std::arch::is_x86_feature_detected!("avx2");
            STATE.store(if detected { 2 } else { 1 }, Ordering::Relaxed);
            detected
        }
    }
}

#[cfg(test)]
mod test {
    use super::{BitPacker, BitUnpacker};

    fn create_bitpacker(len: usize, num_bits: u8) -> (BitUnpacker, Vec<u64>, Vec<u8>) {
        let mut data = Vec::new();
        let mut bitpacker = BitPacker::new();
        let max_val: u64 = (1u64 << num_bits as u64) - 1u64;
        let vals: Vec<u64> = (0u64..len as u64)
            .map(|i| if max_val == 0 { 0 } else { i % max_val })
            .collect();
        for &val in &vals {
            bitpacker.write(val, num_bits, &mut data).unwrap();
        }
        bitpacker.close(&mut data).unwrap();
        assert_eq!(data.len(), ((num_bits as usize) * len).div_ceil(8));
        let bitunpacker = BitUnpacker::new(num_bits);
        (bitunpacker, vals, data)
    }

    fn test_bitpacker_util(len: usize, num_bits: u8) {
        let (bitunpacker, vals, data) = create_bitpacker(len, num_bits);
        for (i, val) in vals.iter().enumerate() {
            assert_eq!(bitunpacker.get(i as u32, &data), *val);
        }
    }

    #[test]
    fn test_bitpacker() {
        test_bitpacker_util(10, 3);
        test_bitpacker_util(10, 0);
        test_bitpacker_util(10, 1);
        test_bitpacker_util(6, 14);
        test_bitpacker_util(1000, 14);
    }

    use proptest::prelude::*;

    fn num_bits_strategy() -> impl Strategy<Value = u8> {
        prop_oneof!(Just(0), Just(1), 2u8..56u8, Just(56), Just(64),)
    }

    fn vals_strategy() -> impl Strategy<Value = (u8, Vec<u64>)> {
        (num_bits_strategy(), 0usize..100usize).prop_flat_map(|(num_bits, len)| {
            let max_val = if num_bits == 64 {
                u64::MAX
            } else {
                (1u64 << num_bits as u32) - 1
            };
            let vals = proptest::collection::vec(0..=max_val, len);
            vals.prop_map(move |vals| (num_bits, vals))
        })
    }

    fn test_bitpacker_aux(num_bits: u8, vals: &[u64]) {
        let mut buffer: Vec<u8> = Vec::new();
        let mut bitpacker = BitPacker::new();
        for &val in vals {
            bitpacker.write(val, num_bits, &mut buffer).unwrap();
        }
        bitpacker.flush(&mut buffer).unwrap();
        assert_eq!(buffer.len(), (vals.len() * num_bits as usize).div_ceil(8));
        let bitunpacker = BitUnpacker::new(num_bits);
        let max_val = if num_bits == 64 {
            u64::MAX
        } else {
            (1u64 << num_bits) - 1
        };
        for (i, val) in vals.iter().copied().enumerate() {
            assert!(val <= max_val);
            assert_eq!(bitunpacker.get(i as u32, &buffer), val);
        }
        for start in 0..=vals.len() {
            let remaining = vals.len() - start;
            for len in [0, remaining.min(1), remaining / 2, remaining] {
                let mut output = vec![u64::MAX; len];
                bitunpacker.get_range(start as u32, &buffer, &mut output);
                assert_eq!(output, vals[start..start + len]);
            }
        }
    }

    #[test]
    fn test_get_range_all_bit_widths() {
        for num_bits in (0..=56).chain(std::iter::once(64)) {
            let mask = u64::MAX.checked_shr(64 - num_bits as u32).unwrap_or(0);
            for len in [0, 1, 2, 7, 8, 9, 31, 32, 33, 63, 64, 65, 255, 256, 257] {
                let vals: Vec<u64> = (0..len)
                    .map(|i| (i as u64).wrapping_mul(0x9e3779b97f4a7c15) & mask)
                    .collect();
                test_bitpacker_aux(num_bits, &vals);
            }
        }
    }

    #[test]
    #[should_panic(expected = "Requested range is out of bounds")]
    fn test_get_range_out_of_bounds() {
        BitUnpacker::new(3).get_range(2, &[0], &mut [0]);
    }

    proptest::proptest! {
        #[test]
        fn test_bitpacker_proptest((num_bits, vals) in vals_strategy()) {
            test_bitpacker_aux(num_bits, &vals);
        }
    }

    #[test]
    #[should_panic]
    fn test_get_batch_panics_over_32_bits() {
        let bitunpacker = BitUnpacker::new(33);
        let mut output: [u32; 1] = [0u32];
        bitunpacker.get_batch_u32s(0, &[0, 0, 0, 0, 0, 0, 0, 0], &mut output[..]);
    }

    #[test]
    fn test_get_batch_limit() {
        let bitunpacker = BitUnpacker::new(1);
        let mut output: [u32; 3] = [0u32, 0u32, 0u32];
        bitunpacker.get_batch_u32s(8 * 4 - 3, &[0u8, 0u8, 0u8, 0u8], &mut output[..]);
    }

    #[test]
    #[should_panic]
    fn test_get_batch_panics_when_off_scope() {
        let bitunpacker = BitUnpacker::new(1);
        let mut output: [u32; 3] = [0u32, 0u32, 0u32];
        // We are missing exactly one bit.
        bitunpacker.get_batch_u32s(8 * 4 - 2, &[0u8, 0u8, 0u8, 0u8], &mut output[..]);
    }

    proptest::proptest! {
        #[test]
        fn test_get_batch_u32s_proptest(num_bits in 0u8..=32u8) {
            let mask =
                if num_bits == 32u8 {
                    u32::MAX
                } else {
                    (1u32 << num_bits) - 1
                };
            let mut buffer: Vec<u8> = Vec::new();
            let mut bitpacker = BitPacker::new();
            for val in 0..100 {
                bitpacker.write(val & mask as u64, num_bits, &mut buffer).unwrap();
            }
            bitpacker.flush(&mut buffer).unwrap();
            let bitunpacker = BitUnpacker::new(num_bits);
            let mut output: Vec<u32> = Vec::new();
            for len in [0, 1, 2, 32, 33, 34, 64] {
                for start_idx in 0u32..32u32 {
                    output.resize(len, 0);
                    bitunpacker.get_batch_u32s(start_idx, &buffer, &mut output);
                    for (i, output_byte) in output.iter().enumerate() {
                        let expected = (start_idx + i as u32) & mask;
                        assert_eq!(*output_byte, expected);
                    }
                }
            }
        }
    }

    #[test]
    fn test_get_range_all_bit_widths_and_alignments() {
        for num_bits in (0u8..=56).chain(std::iter::once(64)) {
            let mask: u64 = if num_bits == 64 {
                u64::MAX
            } else {
                (1u64 << num_bits) - 1
            };
            let total = 200usize;
            let vals: Vec<u64> = (0..total)
                .map(|i| (i as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ 0xa5a5_5a5a_f00d_cafe)
                .map(|v| v & mask)
                .collect();
            let mut buffer: Vec<u8> = Vec::new();
            let mut bitpacker = BitPacker::new();
            for &val in &vals {
                bitpacker.write(val, num_bits, &mut buffer).unwrap();
            }
            bitpacker.close(&mut buffer).unwrap();
            let bitunpacker = BitUnpacker::new(num_bits);

            for start in [
                0usize, 1, 2, 3, 4, 5, 6, 7, 8, 9, 15, 16, 63, 64, 128, 190, 199,
            ] {
                for len in [
                    0usize, 1, 2, 3, 4, 7, 8, 9, 15, 16, 17, 32, 63, 64, 65, 128, 131,
                ] {
                    if start + len > total {
                        continue;
                    }
                    let mut out = vec![0xdead_beef_u64; len];
                    bitunpacker.get_range(start as u32, &buffer, &mut out);
                    assert_eq!(
                        &out[..],
                        &vals[start..start + len],
                        "mismatch for num_bits={num_bits}, start={start}, len={len}"
                    );
                }
            }
            // Exact end-of-buffer slices (zero trailing padding).
            for len in [1usize, 4, 7, 8, 16, 32, 64, 65, total] {
                let start = total - len;
                let mut out = vec![0xdead_beef_u64; len];
                bitunpacker.get_range(start as u32, &buffer, &mut out);
                assert_eq!(
                    &out[..],
                    &vals[start..total],
                    "tail mismatch for num_bits={num_bits}, start={start}, len={len}"
                );
            }
        }
    }

    #[test]
    fn test_get_pair_all_bit_widths() {
        for num_bits in (0u8..=56).chain(std::iter::once(64)) {
            let mask: u64 = if num_bits == 64 {
                u64::MAX
            } else {
                (1u64 << num_bits) - 1
            };
            for len in [2usize, 3, 7, 8, 9, 32, 65] {
                let vals: Vec<u64> = (0..len)
                    .map(|i| (i as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15) & mask)
                    .collect();
                let mut buffer: Vec<u8> = Vec::new();
                let mut bitpacker = BitPacker::new();
                for &val in &vals {
                    bitpacker.write(val, num_bits, &mut buffer).unwrap();
                }
                bitpacker.close(&mut buffer).unwrap();
                let bitunpacker = BitUnpacker::new(num_bits);
                for i in 0..len - 1 {
                    assert_eq!(
                        bitunpacker.get_pair(i as u32, &buffer),
                        (vals[i], vals[i + 1]),
                        "mismatch for num_bits={num_bits}, len={len}, i={i}"
                    );
                }
            }
        }
    }
}
