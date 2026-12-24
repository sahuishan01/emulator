//! General shader program header (SPH) reader for guest programs.
//!
//! Field positions are written from memory of NVIDIA's public SPH
//! description and are unverified until real programs render correctly.
//! Only what the translator needs is exposed; the output register layout of
//! fragment programs is derived here so the executor, the translator and the
//! report agree on one rule.

/// Header size in bytes; code starts right after it.
pub const BYTES: usize = 80;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Vertex,
    Pixel,
    /// Any other `sph_type` (compute-like or reserved), with the raw value.
    Other(u8),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    pub words: [u32; 20],
}

/// One colour output component and the register that holds it at EXIT.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ColorOutput {
    pub target: u8,
    pub component: u8,
    pub register: u8,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FragmentOutputs {
    pub colors: Vec<ColorOutput>,
    pub sample_mask: Option<u8>,
    pub depth: Option<u8>,
}

impl Header {
    pub fn parse(bytes: &[u8]) -> Option<Header> {
        let bytes = bytes.get(..BYTES)?;
        let mut words = [0u32; 20];
        for (w, b) in words.iter_mut().zip(bytes.chunks_exact(4)) {
            *w = u32::from_le_bytes(b.try_into().expect("word"));
        }
        Some(Header { words })
    }
    fn bits(&self, word: usize, at: u32, width: u32) -> u32 {
        (self.words[word] >> at) & ((1u32 << width) - 1)
    }
    pub fn kind(&self) -> Kind {
        match self.bits(0, 0, 5) {
            1 => Kind::Vertex,
            2 => Kind::Pixel,
            other => Kind::Other(other as u8),
        }
    }
    /// SPH type 1 is shared by multiple graphics stages. Check the stage
    /// field independently before treating it as a vertex program.
    pub fn is_vertex_program(&self) -> bool {
        self.kind() == Kind::Vertex && self.bits(0, 10, 4) == 1 && self.version() == 3
    }
    /// Type 1 OmapSystemValuesB, position XYZW at bit 428.
    pub fn vertex_position_mask(&self) -> Option<u8> {
        self.is_vertex_program().then(|| self.bits(13, 12, 4) as u8)
    }
    /// Type 1 OmapSystemValuesC starts at bit 576, after the
    /// 128 generic component bits and 16 color component bits.
    pub fn vertex_clip_mask(&self) -> Option<u8> {
        self.is_vertex_program().then(|| self.bits(18, 0, 8) as u8)
    }
    /// Type 1 OmapRtArrayIndex in OmapSystemValuesB.
    pub fn exports_layer(&self) -> bool {
        self.is_vertex_program() && self.bits(13, 9, 1) != 0
    }
    pub fn version(&self) -> u32 {
        self.bits(0, 5, 5)
    }
    /// Fragment: writes to more than one render target.
    pub fn mrt_enable(&self) -> bool {
        self.bits(0, 14, 1) != 0
    }
    /// NVIDIA SPHv3 type 2. Only a color-only pixel shader without
    /// memory effects can be culled before scalar fragment execution.
    pub fn permits_depth_rejection(&self) -> bool {
        self.kind() == Kind::Pixel
            && self.version() == 3
            && self.bits(0, 10, 4) == 5
            && self.bits(0, 16, 1) == 0
            && self.bits(0, 26, 1) == 0
            && self
                .fragment_outputs()
                .is_some_and(|o| o.depth.is_none() && o.sample_mask.is_none())
    }
    pub fn kills_pixels(&self) -> bool {
        self.bits(0, 15, 1) != 0
    }
    pub fn sass_version(&self) -> u32 {
        self.bits(0, 17, 4)
    }
    /// Each enabled render target occupies four registers. Disabled
    /// components leave holes, disabled targets consume no registers.
    /// The sample-mask slot precedes depth even without a mask export.
    pub fn fragment_outputs(&self) -> Option<FragmentOutputs> {
        if self.kind() != Kind::Pixel {
            return None;
        }
        let mut next = 0u8;
        let mut colors = Vec::new();
        for target in 0..8u8 {
            let mask = self.bits(18, u32::from(target) * 4, 4);
            if mask == 0 {
                continue;
            }
            for component in 0..4u8 {
                if mask & (1 << component) != 0 {
                    colors.push(ColorOutput {
                        target,
                        component,
                        register: next + component,
                    });
                }
            }
            next += 4;
        }
        let sample_mask = (self.bits(19, 0, 1) != 0).then_some(next);
        let depth = (self.bits(19, 1, 1) != 0).then_some(next + 1);
        Some(FragmentOutputs {
            colors,
            sample_mask,
            depth,
        })
    }
}
