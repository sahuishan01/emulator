//! Original bounded BC1/BC3/BC4/BC5/BC7 UNORM decoding and 2D pitch/block-linear storage.
//! No sRGB conversion, mip chains, arrays or compressed render targets.

mod bc6h;
mod bc7;
mod storage;
pub use bc6h::decode_bc6h_block;
pub use bc7::decode_bc7_block;
pub use storage::{storage_range, storage_size, unpack_2d, StorageLayout};

use std::fmt;

pub const MAX_DECODED_BYTES: usize = 128 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DecodeError {
    InvalidDimensions,
    SizeOverflow,
    AllocationLimit,
    InputLength { expected: usize, actual: usize },
    AllocationFailed,
    InvalidLayout,
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidDimensions => write!(f, "texture dimensions must be nonzero"),
            Self::SizeOverflow => write!(f, "texture size overflows"),
            Self::AllocationLimit => write!(f, "decoded texture exceeds the allocation limit"),
            Self::InputLength { expected, actual } => {
                write!(f, "texture input has {actual} bytes, expected {expected}")
            }
            Self::AllocationFailed => write!(f, "decoded texture allocation failed"),
            Self::InvalidLayout => write!(f, "unsupported or invalid texture storage layout"),
        }
    }
}
impl std::error::Error for DecodeError {}

/// Expand one little-endian BC1 RGBA block into row-major RGBA8 pixels.
/// Endpoints are normalized from RGB565, interpolation uses that precision,
/// and the result is rounded to the nearest UNORM8 value once, with ties up.
pub fn decode_bc1_block(block: &[u8; 8]) -> [[u8; 4]; 16] {
    colors(block, false)
}
fn colors(block: &[u8; 8], four: bool) -> [[u8; 4]; 16] {
    let first = u16::from_le_bytes([block[0], block[1]]);
    let second = u16::from_le_bytes([block[2], block[3]]);
    let indices = u32::from_le_bytes(block[4..8].try_into().expect("fixed block"));
    let mut palette = [[0_u8; 4]; 4];
    for (index, color) in palette.iter_mut().enumerate() {
        if !four && first <= second && index == 3 {
            continue; // Transparent black in the RGBA three-color mode.
        }
        color[3] = 255;
        for (channel, (shift, mask)) in [(11, 31_u32), (5, 63), (0, 31)].into_iter().enumerate() {
            let a = (u32::from(first) >> shift) & mask;
            let b = (u32::from(second) >> shift) & mask;
            let (value, divisor) = match index {
                0 => (a, mask),
                1 => (b, mask),
                2 if four || first > second => (2 * a + b, 3 * mask),
                3 => (a + 2 * b, 3 * mask),
                _ => (a + b, 2 * mask),
            };
            color[channel] = ((value * 255 + divisor / 2) / divisor) as u8;
        }
    }
    std::array::from_fn(|pixel| palette[((indices >> (2 * pixel)) & 3) as usize])
}

/// One interpolated UNORM channel: two endpoints and sixteen little-endian
/// 3-bit indices. BC3 alpha, BC4 and BC5 share this block. Interpolation is
/// normalized first and rounded to UNORM8 once (ties up).
fn channel(block: &[u8; 8]) -> [u8; 16] {
    let a = u32::from(block[0]);
    let b = u32::from(block[1]);
    let mut ramp = [0u8; 8];
    ramp[0] = a as u8;
    ramp[1] = b as u8;
    for (i, out) in ramp.iter_mut().enumerate().skip(2) {
        *out = if a > b {
            (((8 - i) as u32 * a + (i - 1) as u32 * b + 3) / 7) as u8
        } else if i < 6 {
            (((6 - i) as u32 * a + (i - 1) as u32 * b + 2) / 5) as u8
        } else if i == 6 {
            0
        } else {
            255
        };
    }
    let indices = u64::from_le_bytes(*block) >> 16;
    std::array::from_fn(|i| ramp[((indices >> (3 * i)) & 7) as usize])
}

/// DXT5/BC3: an interpolated alpha block and an always-four-color RGB block.
pub fn decode_bc3_block(block: &[u8; 16]) -> [[u8; 4]; 16] {
    let alpha = channel(block[..8].try_into().expect("alpha block"));
    let mut out = colors(block[8..].try_into().expect("color block"), true);
    for (p, a) in out.iter_mut().zip(alpha) {
        p[3] = a;
    }
    out
}

/// Decode tightly packed unsigned BC4 blocks to RGBA8 with the value in red.
/// Absent channels are zero except alpha, which is opaque.
pub fn decode_bc4_rgba8(input: &[u8], width: u32, height: u32) -> Result<Vec<u8>, DecodeError> {
    decode_channels::<1>(input, width, height)
}

/// Decode tightly packed unsigned BC5 blocks to RGBA8 (red, then green).
pub fn decode_bc5_rgba8(input: &[u8], width: u32, height: u32) -> Result<Vec<u8>, DecodeError> {
    decode_channels::<2>(input, width, height)
}

fn decode_channels<const N: usize>(
    input: &[u8],
    width: u32,
    height: u32,
) -> Result<Vec<u8>, DecodeError> {
    if width == 0 || height == 0 {
        return Err(DecodeError::InvalidDimensions);
    }
    let width = usize::try_from(width).map_err(|_| DecodeError::SizeOverflow)?;
    let height = usize::try_from(height).map_err(|_| DecodeError::SizeOverflow)?;
    let size = width
        .checked_mul(height)
        .and_then(|v| v.checked_mul(4))
        .ok_or(DecodeError::SizeOverflow)?;
    if size > MAX_DECODED_BYTES {
        return Err(DecodeError::AllocationLimit);
    }
    let bx = width.div_ceil(4);
    let expected = bx
        .checked_mul(height.div_ceil(4))
        .and_then(|v| v.checked_mul(8 * N))
        .ok_or(DecodeError::SizeOverflow)?;
    if input.len() != expected {
        return Err(DecodeError::InputLength {
            expected,
            actual: input.len(),
        });
    }
    let mut output = Vec::new();
    output
        .try_reserve_exact(size)
        .map_err(|_| DecodeError::AllocationFailed)?;
    output.resize(size, 0);
    for pixel in output.chunks_exact_mut(4) {
        pixel[3] = 255;
    }
    for (i, half) in input.chunks_exact(8).enumerate() {
        let (block, lane) = (i / N, i % N);
        let values = channel(half.try_into().expect("block"));
        for (p, value) in values.into_iter().enumerate() {
            let x = block % bx * 4 + p % 4;
            let y = block / bx * 4 + p / 4;
            if x < width && y < height {
                output[(y * width + x) * 4 + lane] = value;
            }
        }
    }
    Ok(output)
}

/// Decode tightly packed BC3 2D blocks, cropping partial edge blocks.
pub fn decode_bc3_rgba8(input: &[u8], width: u32, height: u32) -> Result<Vec<u8>, DecodeError> {
    if width == 0 || height == 0 {
        return Err(DecodeError::InvalidDimensions);
    }
    let width = usize::try_from(width).map_err(|_| DecodeError::SizeOverflow)?;
    let height = usize::try_from(height).map_err(|_| DecodeError::SizeOverflow)?;
    let size = width
        .checked_mul(height)
        .and_then(|v| v.checked_mul(4))
        .ok_or(DecodeError::SizeOverflow)?;
    if size > MAX_DECODED_BYTES {
        return Err(DecodeError::AllocationLimit);
    }
    let bx = width.div_ceil(4);
    let expected = bx
        .checked_mul(height.div_ceil(4))
        .and_then(|v| v.checked_mul(16))
        .ok_or(DecodeError::SizeOverflow)?;
    if input.len() != expected {
        return Err(DecodeError::InputLength {
            expected,
            actual: input.len(),
        });
    }
    let mut output = Vec::new();
    output
        .try_reserve_exact(size)
        .map_err(|_| DecodeError::AllocationFailed)?;
    output.resize(size, 0);
    for (i, block) in input.chunks_exact(16).enumerate() {
        for (p, color) in decode_bc3_block(block.try_into().expect("block"))
            .iter()
            .enumerate()
        {
            let x = i % bx * 4 + p % 4;
            let y = i / bx * 4 + p / 4;
            if x < width && y < height {
                let a = (y * width + x) * 4;
                output[a..a + 4].copy_from_slice(color);
            }
        }
    }
    Ok(output)
}

/// Decode a tightly packed 2D image. Edge blocks are cropped to its dimensions.
pub fn decode_bc1_rgba8(input: &[u8], width: u32, height: u32) -> Result<Vec<u8>, DecodeError> {
    if width == 0 || height == 0 {
        return Err(DecodeError::InvalidDimensions);
    }
    let width = usize::try_from(width).map_err(|_| DecodeError::SizeOverflow)?;
    let height = usize::try_from(height).map_err(|_| DecodeError::SizeOverflow)?;
    let output_size = width
        .checked_mul(height)
        .and_then(|n| n.checked_mul(4))
        .ok_or(DecodeError::SizeOverflow)?;
    if output_size > MAX_DECODED_BYTES {
        return Err(DecodeError::AllocationLimit);
    }
    let blocks_x = width.div_ceil(4);
    let blocks_y = height.div_ceil(4);
    let expected = blocks_x
        .checked_mul(blocks_y)
        .and_then(|n| n.checked_mul(8))
        .ok_or(DecodeError::SizeOverflow)?;
    if input.len() != expected {
        return Err(DecodeError::InputLength {
            expected,
            actual: input.len(),
        });
    }
    let mut output = Vec::new();
    output
        .try_reserve_exact(output_size)
        .map_err(|_| DecodeError::AllocationFailed)?;
    output.resize(output_size, 0);
    for (index, block) in input.chunks_exact(8).enumerate() {
        let pixels = decode_bc1_block(block.try_into().expect("complete block"));
        for (pixel, color) in pixels.iter().enumerate() {
            let x = (index % blocks_x) * 4 + pixel % 4;
            let y = (index / blocks_x) * 4 + pixel / 4;
            if x < width && y < height {
                let offset = (y * width + x) * 4;
                output[offset..offset + 4].copy_from_slice(color);
            }
        }
    }
    Ok(output)
}

/// Decode tightly packed BC7 (BPTC) 2D blocks, cropping partial edge blocks.
pub fn decode_bc7_rgba8(input: &[u8], width: u32, height: u32) -> Result<Vec<u8>, DecodeError> {
    decode_blocks(input, width, height, decode_bc7_block)
}

/// Decode BC6H blocks into tightly packed RGBA half floats with alpha one.
pub fn decode_bc6h_rgba16f(
    input: &[u8],
    width: u32,
    height: u32,
    signed: bool,
) -> Result<Vec<u8>, DecodeError> {
    decode_blocks(input, width, height, |block| {
        decode_bc6h_block(block, signed).map(|[r, g, b]| {
            let mut texel = [0; 8];
            for (out, half) in texel.chunks_exact_mut(2).zip([r, g, b, 0x3c00]) {
                out.copy_from_slice(&half.to_le_bytes());
            }
            texel
        })
    })
}

/// Crop 16-byte blocks of 4x4 texels to an image without padding.
fn decode_blocks<const N: usize>(
    input: &[u8],
    width: u32,
    height: u32,
    decode: impl Fn(&[u8; 16]) -> [[u8; N]; 16],
) -> Result<Vec<u8>, DecodeError> {
    if width == 0 || height == 0 {
        return Err(DecodeError::InvalidDimensions);
    }
    let width = usize::try_from(width).map_err(|_| DecodeError::SizeOverflow)?;
    let height = usize::try_from(height).map_err(|_| DecodeError::SizeOverflow)?;
    let size = width
        .checked_mul(height)
        .and_then(|v| v.checked_mul(N))
        .ok_or(DecodeError::SizeOverflow)?;
    if size > MAX_DECODED_BYTES {
        return Err(DecodeError::AllocationLimit);
    }
    let bx = width.div_ceil(4);
    let expected = bx
        .checked_mul(height.div_ceil(4))
        .and_then(|v| v.checked_mul(16))
        .ok_or(DecodeError::SizeOverflow)?;
    if input.len() != expected {
        return Err(DecodeError::InputLength {
            expected,
            actual: input.len(),
        });
    }
    let mut output = Vec::new();
    output
        .try_reserve_exact(size)
        .map_err(|_| DecodeError::AllocationFailed)?;
    output.resize(size, 0);
    for (i, block) in input.chunks_exact(16).enumerate() {
        for (p, color) in decode(block.try_into().expect("block")).iter().enumerate() {
            let x = i % bx * 4 + p % 4;
            let y = i / bx * 4 + p / 4;
            if x < width && y < height {
                let a = (y * width + x) * N;
                output[a..a + N].copy_from_slice(color);
            }
        }
    }
    Ok(output)
}

/// NVIDIA Tegra TIC (Texture Image Control) descriptor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TicHeader {
    pub address: u64,
    pub width: u32,
    pub height: u32,
    pub depth: u32,
    pub format: u32,
    pub block_linear_height_log2: u8,
}

impl TicHeader {
    pub fn parse(bytes: &[u8]) -> Result<Self, DecodeError> {
        if bytes.len() < 32 {
            return Err(DecodeError::InvalidLayout);
        }
        let w0 = u32::from_le_bytes(bytes[0..4].try_into().unwrap());
        let w1 = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
        let w2 = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
        let w3 = u32::from_le_bytes(bytes[12..16].try_into().unwrap());
        let w4 = u32::from_le_bytes(bytes[16..20].try_into().unwrap());

        let w5 = u32::from_le_bytes(bytes[20..24].try_into().unwrap());
        // Maxwell B197 pitch and block-linear headers share the extent
        // and address fields. Word 3 holds layout-specific data.
        let block_linear_height_log2 = match (w2 >> 21) & 7 {
            2 if w1 & 31 == 0 => 0,
            3 if w1 & 511 == 0 && (w3 >> 3) & 7 <= 5 => ((w3 >> 3) & 7) as u8,
            _ => return Err(DecodeError::InvalidLayout),
        };
        let format = w0 & 0x7f;
        let address = (u64::from(w2 & 0xffff) << 32) | u64::from(w1);
        let width = (w4 & 0xffff) + 1;
        let height = (w5 & 0xffff) + 1;
        let depth = ((w5 >> 16) & 0x3fff) + 1;

        Ok(Self {
            address,
            width,
            height,
            depth,
            format,
            block_linear_height_log2,
        })
    }
}

/// NVIDIA Tegra TSC (Texture Sampler Control) descriptor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TscHeader {
    pub wrap_s: u32,
    pub wrap_t: u32,
    pub wrap_r: u32,
    pub min_filter: u32,
    pub mag_filter: u32,
    pub mip_filter: u32,
    /// Filtering at the edges of cube faces: 0 by the wrap modes, 1 clamped,
    /// 2 and 3 with the texels of the next face.
    pub cube_filter: u32,
}
impl TscHeader {
    pub fn across_faces(&self) -> bool {
        self.cube_filter >= 2
    }
}

impl TscHeader {
    pub fn parse(bytes: &[u8]) -> Result<Self, DecodeError> {
        if bytes.len() < 32 {
            return Err(DecodeError::InvalidLayout);
        }
        let w0 = u32::from_le_bytes(bytes[0..4].try_into().unwrap());
        let w1 = u32::from_le_bytes(bytes[4..8].try_into().unwrap());

        let wrap_s = w0 & 7;
        let wrap_t = (w0 >> 3) & 7;
        let wrap_r = (w0 >> 6) & 7;
        let min_filter = (w1 >> 4) & 3;
        let mag_filter = w1 & 7;
        let mip_filter = (w1 >> 6) & 3;

        Ok(Self {
            wrap_s,
            wrap_t,
            wrap_r,
            min_filter,
            mag_filter,
            mip_filter,
            cube_filter: (w1 >> 8) & 3,
        })
    }
}
