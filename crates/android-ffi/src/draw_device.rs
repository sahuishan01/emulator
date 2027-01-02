//! Hands whole draws to the Vulkan device behind the C boundary.
//! The callee borrows everything only for the duration of the call.
use emulator_gpu::{Accelerator, HostBlend, HostDraw, HostImage, HostTexture};
use std::{
    collections::HashMap,
    ptr::{null, null_mut},
    sync::Arc,
};

#[repr(C)]
pub struct DrawTexture {
    /// Names the texels. Zero is never used.
    key: u64,
    /// One tightly packed level each, layer by layer.
    texels: *const *const u8,
    /// Of each level, or the image that is each layer if `resident` is set.
    lengths: *const u64,
    format: u32,
    width: u32,
    height: u32,
    layers: u32,
    levels: u32,
    /// 0 for one image, 1 for an array, 2 for a volume whose slices are the layers,
    /// 3 for a cube whose faces are.
    kind: u32,
    swizzle: [u32; 4],
    wrap: [u32; 3],
    linear: u32,
    linear_mips: u32,
    lod: [f32; 2],
    resident: u32,
    reduction: u32,
}
#[repr(C)]
pub struct DrawBank {
    bytes: *const u8,
    length: u64,
}
#[repr(C)]
pub struct DrawStorage {
    layers: *const u64,
    layer_count: u32,
    size: [u32; 2],
    reserved: u32,
}
#[repr(C)]
pub struct DrawRequest {
    program: u64,
    vertex_code: *const u32,
    fragment_code: *const u32,
    vertices: *const f32,
    banks: *const DrawBank,
    textures: *const DrawTexture,
    /// Texture keys and images that will not be used again.
    retired: *const u64,
    pixels: *mut u8,
    pixels_length: u64,
    /// The image drawn to, uploaded to or read. Zero for a draw that only has
    /// a depth attachment.
    target: u64,
    /// Images for the colour outputs after the first, as large as `target`.
    others: *const u64,
    /// Multi-layer storage targets written by fragment storage instructions.
    storage: *const DrawStorage,
    vertex_words: u32,
    fragment_words: u32,
    vertex_count: u32,
    /// Vectors that follow the position of a vertex.
    varyings: u32,
    bank_count: u32,
    texture_count: u32,
    retired_count: u32,
    format: u32,
    size: [u32; 2],
    region: [u32; 4],
    scissor: [u32; 4],
    /// The packed factors for each colour output, or zero without blending.
    blends: [u32; 4],
    /// Of `others`.
    other_formats: [u32; 3],
    load: u32,
    count: u32,
    operation: u32,
    other_count: u32,
    /// The depth attachment or zero, at least as large as the target.
    depth: u64,
    depth_format: u32,
    depth_function: u32,
    depth_write: u32,
    depth_size: [u32; 2],
    /// Whether the seven words after it hold a stencil test.
    stencil: u32,
    stencil_operations: [u32; 3],
    stencil_function: u32,
    stencil_reference: u32,
    stencil_compare_mask: u32,
    stencil_write_mask: u32,
    storage_count: u32,
    /// The fragment program writes to the buffer for marks.
    marks: u32,
    /// The seven fields after this describe a translated vertex program.
    indices: *const u32,
    index_count: u32,
    /// One more than the vectors it hands on, or zero without one. Then
    /// `varyings` counts its attributes after the first.
    raw: u32,
    /// 1 leaves out triangles that show their front, 2 their back.
    cull: u32,
    /// Corners in clockwise order as seen show the front.
    clockwise: u32,
    /// Draw depths beyond zero and one as the nearer of the two.
    clamp: u32,
    /// How many of the last textures the vertex program reads.
    vertex_textures: u32,
    /// Set by the callee.
    passed: u64,
}
impl DrawRequest {
    fn moving(operation: u32, image: &HostImage, region: [u32; 4]) -> Self {
        Self {
            target: image.id,
            format: image.format as u32,
            ..Self::new(operation, image.size, region)
        }
    }
    fn new(operation: u32, size: [u32; 2], region: [u32; 4]) -> Self {
        Self {
            program: 0,
            vertex_code: null(),
            fragment_code: null(),
            vertices: null(),
            banks: null(),
            textures: null(),
            retired: null(),
            pixels: null_mut(),
            pixels_length: 0,
            target: 0,
            others: null(),
            storage: null(),
            vertex_words: 0,
            fragment_words: 0,
            vertex_count: 0,
            varyings: 0,
            bank_count: 0,
            texture_count: 0,
            retired_count: 0,
            format: 0,
            size,
            region,
            scissor: [0; 4],
            blends: [0; 4],
            other_formats: [0; 3],
            load: 0,
            count: 0,
            operation,
            other_count: 0,
            depth: 0,
            depth_format: 0,
            depth_function: 0,
            depth_write: 0,
            depth_size: [0; 2],
            stencil: 0,
            stencil_operations: [0; 3],
            stencil_function: 0,
            stencil_reference: 0,
            stencil_compare_mask: 0,
            stencil_write_mask: 0,
            storage_count: 0,
            marks: 0,
            indices: null(),
            index_count: 0,
            raw: 0,
            cull: 0,
            clockwise: 0,
            clamp: 0,
            vertex_textures: 0,
            passed: 0,
        }
    }
}
const DRAW: u32 = 0;
const UPLOAD: u32 = 1;
const READ: u32 = 2;
const MARKS: u32 = 4;
const FILL: u32 = 5;
const PASSED: u32 = 6;
const FORGET: u32 = 7;
const COPY: u32 = 8;
/// Zero after success. After one, the contents of every image are lost; any
/// other result means that nothing changed.
pub type DrawCallback = extern "C" fn(request: *mut DrawRequest) -> u32;

struct Known {
    key: u64,
    /// Holding them keeps their addresses from naming anything else.
    texels: Vec<Arc<[u8]>>,
    used: u64,
}
/// Format, size, layers, kind and levels, then where the texels are.
type Contents = ([u32; 6], Vec<usize>);
pub(crate) struct DrawDevice {
    callback: DrawCallback,
    /// Uploaded textures.
    known: HashMap<Contents, Known>,
    /// Bytes of their texels.
    kept: usize,
    /// The last key or time of use that was given.
    next: u64,
    failures: u32,
}
/// A device that keeps failing would only add its delay to every submission.
const MAX_FAILURES: u32 = 3;
/// Texels kept on the device between draws.
const KEPT_BYTES: usize = 768 << 20;

impl DrawDevice {
    pub fn new(callback: DrawCallback) -> Self {
        Self {
            callback,
            known: HashMap::new(),
            kept: 0,
            next: 1,
            failures: 0,
        }
    }
    fn key(&mut self, texture: &HostTexture) -> u64 {
        let shape = [
            texture.format as u32,
            texture.size[0],
            texture.size[1],
            texture.layers,
            texture.kind as u32,
            texture.levels,
        ];
        let places = texture.texels.iter().map(|t| t.as_ptr() as usize);
        self.next += 1;
        let now = self.next;
        let entry = self.known.entry((shape, places.collect()));
        let known = entry.or_insert_with(|| {
            self.kept += texture.texels.iter().map(|t| t.len()).sum::<usize>();
            Known {
                key: now,
                texels: texture.texels.clone(),
                used: now,
            }
        });
        known.used = now;
        known.key
    }
    /// Forget old textures that nothing used after `now`.
    fn retire(&mut self, now: u64) -> Vec<u64> {
        let mut retired = vec![];
        if self.kept <= KEPT_BYTES {
            return retired;
        }
        let old = self.known.iter().filter(|(_, k)| k.used <= now);
        let mut old: Vec<_> = old.map(|(c, k)| (k.used, c.clone())).collect();
        old.sort_unstable();
        // Some more than needed, because the device has to become idle for it.
        for (_, contents) in old {
            if self.kept <= KEPT_BYTES / 4 * 3 {
                break;
            }
            if let Some(gone) = self.known.remove(&contents) {
                self.kept -= gone.texels.iter().map(|t| t.len()).sum::<usize>();
                retired.push(gone.key);
            }
        }
        retired
    }
    /// Run a request, which also releases these textures and unused images.
    fn call(
        &mut self,
        request: &mut DrawRequest,
        mut retired: Vec<u64>,
    ) -> Result<u64, &'static str> {
        if self.failures >= MAX_FAILURES {
            return Err("device-disabled");
        }
        retired.extend(emulator_gpu::retired_images());
        request.retired = retired.as_ptr();
        request.retired_count = retired.len() as u32;
        // Above the code is the line of the check that refused.
        let code = (self.callback)(request);
        match code & 0xff {
            0 => {
                // Only a finished read shows that the device works.
                if request.operation == READ {
                    self.failures = 0;
                }
                Ok(request.passed)
            }
            // A property of this draw, which says nothing about others.
            2 => Err(refusal("device-limit", code >> 8)),
            3 => Err(refusal("device-format", code >> 8)),
            5 => Err("device-depth-filter"),
            4 => Err("device-program"),
            _ => {
                self.failures += 1;
                Err("device-error")
            }
        }
    }
}
/// A refusal with the line of the device's check and the format it is about, if
/// any, so that a log from a phone says which one it was. There are as many names as there are checks.
fn refusal(why: &'static str, at: u32) -> &'static str {
    use std::{
        collections::BTreeMap,
        sync::{Mutex, PoisonError},
    };
    static NAMES: Mutex<BTreeMap<(&'static str, u32), &'static str>> = Mutex::new(BTreeMap::new());
    if at == 0 {
        return why;
    }
    let mut names = NAMES.lock().unwrap_or_else(PoisonError::into_inner);
    if names.len() >= 256 {
        return names.get(&(why, at)).copied().unwrap_or(why);
    }
    names.entry((why, at)).or_insert_with(|| {
        let (line, format) = (at & 0xffff, at >> 16);
        let about = match format {
            0 => String::new(),
            f => format!("-F{}", f - 1),
        };
        Box::leak(format!("{why}-L{line}{about}").into_boxed_str())
    })
}
impl Accelerator for DrawDevice {
    fn upload(
        &mut self,
        image: &HostImage,
        region: [u32; 4],
        rows: &[u8],
    ) -> Result<(), &'static str> {
        let mut request = DrawRequest::moving(UPLOAD, image, region);
        // Only a read writes to its pixels.
        request.pixels = rows.as_ptr().cast_mut();
        request.pixels_length = rows.len() as u64;
        self.call(&mut request, vec![]).map(|_| ())
    }
    fn fill(
        &mut self,
        image: &HostImage,
        region: [u32; 4],
        texel: &[u8],
        mask: u32,
    ) -> Result<(), &'static str> {
        let mut request = DrawRequest::moving(FILL, image, region);
        request.depth_write = (mask & 0xff_ffff != 0).into();
        request.stencil = (mask >> 24 != 0).into();
        // Only a read writes to its pixels.
        request.pixels = texel.as_ptr().cast_mut();
        request.pixels_length = texel.len() as u64;
        self.call(&mut request, vec![]).map(|_| ())
    }
    fn copy(
        &mut self,
        from: &HostImage,
        to: &HostImage,
        region: [u32; 4],
    ) -> Result<(), &'static str> {
        let mut request = DrawRequest::moving(COPY, to, region);
        request.others = &from.id;
        request.other_count = 1;
        self.call(&mut request, vec![]).map(|_| ())
    }
    fn read(
        &mut self,
        image: &HostImage,
        region: [u32; 4],
        rows: &mut [u8],
    ) -> Result<(), &'static str> {
        let mut request = DrawRequest::moving(READ, image, region);
        request.pixels = rows.as_mut_ptr();
        request.pixels_length = rows.len() as u64;
        self.call(&mut request, vec![]).map(|_| ())
    }
    fn marks(&mut self, words: &mut [u32; 256]) -> Result<(), &'static str> {
        let mut request = DrawRequest::new(MARKS, [0; 2], [0; 4]);
        request.pixels = words.as_mut_ptr().cast();
        request.pixels_length = std::mem::size_of_val(words) as u64;
        self.call(&mut request, vec![]).map(|_| ())
    }
    fn passed(&mut self) -> Result<u64, &'static str> {
        self.call(&mut DrawRequest::new(PASSED, [0; 2], [0; 4]), vec![])
    }
    fn forget_passed(&mut self) -> Result<(), &'static str> {
        self.call(&mut DrawRequest::new(FORGET, [0; 2], [0; 4]), vec![])
            .map(|_| ())
    }
    fn draw(&mut self, draw: &HostDraw<'_>) -> Result<(), &'static str> {
        let before = self.next;
        let keys: Vec<u64> = draw
            .textures
            .iter()
            .map(|t| match t.images.first() {
                Some(image) => image.id,
                None => self.key(t),
            })
            .collect();
        let retired = self.retire(before);
        let pointers: Vec<Vec<*const u8>> = draw
            .textures
            .iter()
            .map(|t| t.texels.iter().map(|d| d.as_ptr()).collect())
            .collect();
        let lengths: Vec<Vec<u64>> = draw
            .textures
            .iter()
            .map(|t| {
                let lengths = t.texels.iter().map(|d| d.len() as u64);
                t.images.iter().map(|i| i.id).chain(lengths).collect()
            })
            .collect();
        let textures: Vec<DrawTexture> = draw
            .textures
            .iter()
            .enumerate()
            .map(|(i, t)| DrawTexture {
                key: keys[i],
                texels: pointers[i].as_ptr(),
                lengths: lengths[i].as_ptr(),
                format: t.format as u32,
                width: t.size[0],
                height: t.size[1],
                layers: t.layers,
                levels: t.levels,
                kind: t.kind as u32,
                swizzle: t.swizzle.map(|s| s as u32),
                wrap: t.sampler.wrap.map(|w| w as u32),
                linear: t.sampler.linear.into(),
                linear_mips: t.sampler.linear_mips.into(),
                lod: t.sampler.lod,
                resident: (!t.images.is_empty()).into(),
                reduction: u32::from(t.sampler.reduction),
            })
            .collect();
        let banks: Vec<DrawBank> = draw
            .banks
            .iter()
            .map(|b| DrawBank {
                bytes: b.as_ptr(),
                length: b.len() as u64,
            })
            .collect();
        let ids: Vec<u64> = draw.targets.iter().map(|i| i.id).collect();
        let others = ids.get(1..).unwrap_or(&[]);
        let storage_ids: Vec<Vec<u64>> = draw
            .storage
            .iter()
            .map(|s| s.layers.iter().map(|l| l.id).collect())
            .collect();
        let storage: Vec<DrawStorage> = draw
            .storage
            .iter()
            .zip(&storage_ids)
            .map(|(s, ids)| DrawStorage {
                layers: ids.as_ptr(),
                layer_count: ids.len() as u32,
                size: s.size,
                reserved: 0,
            })
            .collect();
        let varyings = draw.program.locations.len();
        let mut request = DrawRequest {
            program: draw.program.id,
            vertex_code: draw.program.vertex.as_ptr(),
            fragment_code: draw.program.fragment.as_ptr(),
            vertices: draw.vertices.as_ptr(),
            banks: banks.as_ptr(),
            textures: textures.as_ptr(),
            vertex_words: draw.program.vertex.len() as u32,
            fragment_words: draw.program.fragment.len() as u32,
            vertex_count: (draw.vertices.len() / (4 * (varyings + 1))) as u32,
            varyings: varyings as u32,
            bank_count: banks.len() as u32,
            texture_count: textures.len() as u32,
            scissor: draw.scissor,
            others: others.as_ptr(),
            other_count: others.len() as u32,
            storage: storage.as_ptr(),
            storage_count: storage.len() as u32,
            marks: draw.program.marks().into(),
            load: draw.load.into(),
            count: draw.count.into(),
            ..DrawRequest::new(DRAW, draw.size, draw.region)
        };
        if let Some(g) = &draw.geometry {
            let attributes = g.attributes.max(1);
            request.vertices = g.words.as_ptr().cast();
            request.vertex_count = (g.words.len() / (4 * attributes as usize)) as u32;
            request.varyings = attributes - 1;
            request.indices = g.indices.as_ptr();
            request.index_count = g.indices.len() as u32;
            request.raw = varyings as u32 + 1;
            request.cull = g.cull;
            request.clockwise = g.clockwise.into();
            request.clamp = g.clamp.into();
            request.vertex_textures = g.textures;
        }
        // More would not have fitted into the images above either.
        if draw.targets.len() > 4 || draw.blends.len() != draw.targets.len() {
            return Err("device-limit");
        }
        for (word, blend) in request.blends.iter_mut().zip(draw.blends) {
            *word = blend.map_or(0, HostBlend::pack);
        }
        let formats = draw.targets.iter().skip(1).map(|i| i.format as u32);
        for (word, format) in request.other_formats.iter_mut().zip(formats) {
            *word = format;
        }
        if let Some(first) = draw.targets.first() {
            request.target = first.id;
            request.format = first.format as u32;
        }
        if let Some(depth) = draw.depth {
            request.depth = depth.image.id;
            request.depth_format = depth.image.format as u32;
            request.depth_size = depth.image.size;
            request.depth_function = depth.function;
            request.depth_write = depth.write.into();
            if let Some(s) = depth.stencil {
                request.stencil = 1;
                request.stencil_operations = s.operations;
                request.stencil_function = s.function;
                request.stencil_reference = s.reference;
                request.stencil_compare_mask = s.compare_mask;
                request.stencil_write_mask = s.write_mask;
            }
        }
        self.call(&mut request, retired).map(|_| ())
    }
}

/// Draw on the device of the caller, or on the CPU again with null.
#[no_mangle]
pub extern "C" fn emulator_program_set_draw_callback_v1(callback: Option<DrawCallback>) -> u32 {
    std::panic::catch_unwind(|| {
        emulator_gpu::set_accelerator(
            callback.map(|c| Box::new(DrawDevice::new(c)) as Box<dyn Accelerator>),
        );
        0
    })
    .unwrap_or(1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use emulator_gpu::{
        HostDepth, HostFactor, HostFormat, HostGeometry, HostProgram, HostSampler, HostStencil,
        HostSwizzle, HostWrap, ImageKind,
    };
    use std::cell::RefCell;

    fn texture(byte: u8) -> HostTexture {
        HostTexture {
            format: HostFormat::Rgba8,
            size: [2, 1],
            kind: ImageKind::Array,
            layers: 2,
            levels: 1,
            texels: vec![Arc::from([byte; 8]), Arc::from([byte + 1; 8])],
            images: vec![],
            swizzle: [
                HostSwizzle::Blue,
                HostSwizzle::Green,
                HostSwizzle::Red,
                HostSwizzle::One,
            ],
            sampler: HostSampler {
                wrap: [HostWrap::Mirror, HostWrap::ZeroBorder, HostWrap::Clamp],
                linear: true,
                linear_mips: false,
                lod: [0.5, 3.],
                reduction: 0,
            },
        }
    }
    thread_local! { static KEYS: RefCell<Vec<Vec<u64>>> = const { RefCell::new(vec![]) }; }
    extern "C" fn inspect(request: *mut DrawRequest) -> u32 {
        // SAFETY: the caller passes a request that is valid during the call.
        unsafe {
            use std::slice::from_raw_parts as list;
            let r = &mut *request;
            assert_eq!(r.program, 77);
            assert_eq!(list(r.vertex_code, r.vertex_words as usize), [1, 2, 3]);
            assert_eq!(list(r.fragment_code, r.fragment_words as usize), [4, 5]);
            assert_eq!((r.vertex_count, r.varyings), (3, 1));
            assert_eq!(*r.vertices.add(23), 23.);
            let banks = list(r.banks, r.bank_count as usize);
            assert_eq!(list(banks[1].bytes, banks[1].length as usize), [8, 9]);
            let textures = list(r.textures, r.texture_count as usize);
            assert_eq!((textures[2].key, textures[2].resident), (1 << 63 | 5, 1));
            assert_eq!(list(textures[2].lengths, 2), [1 << 63 | 5, 1 << 63 | 8]);
            for (i, t) in textures[..2].iter().enumerate() {
                assert_eq!(t.resident, 0);
                assert_eq!(
                    (t.format, t.width, t.height),
                    (HostFormat::Rgba8 as u32, 2, 1)
                );
                assert_eq!((t.layers, t.levels, t.kind), (2, 1, 1));
                assert_eq!((t.swizzle, t.wrap), ([4, 3, 2, 1], [1, 3, 2]));
                assert_eq!((t.linear, t.linear_mips, t.lod), (1, 0, [0.5, 3.]));
                let texels = list(t.texels, 2);
                let lengths = list(t.lengths, 2);
                assert_eq!(list(texels[1], lengths[1] as usize), [i as u8 * 10 + 1; 8]);
            }
            KEYS.with_borrow_mut(|k| k.push(textures.iter().map(|t| t.key).collect()));
            assert_eq!(r.format, HostFormat::Bgra8 as u32);
            assert_eq!(
                (r.size, r.region, r.scissor),
                ([9, 8], [1, 2, 3, 4], [5, 6, 7, 8])
            );
            assert_eq!(
                (r.blends, r.other_formats, r.load, r.count),
                (
                    [0x13_1032, 0, 0x1_0001, 0],
                    [HostFormat::R16f as u32, HostFormat::Bgra8 as u32, 0],
                    1,
                    0
                )
            );
            assert_eq!((r.operation, r.target), (DRAW, 1 << 63 | 4));
            assert_eq!((r.depth, r.depth_size), (1 << 63 | 9, [16, 8]));
            assert_eq!(
                (r.depth_format, r.depth_function, r.depth_write),
                (13, 3, 1)
            );
            assert_eq!((r.stencil, r.stencil_operations), (1, [0, 1, 2]));
            assert_eq!((r.stencil_function, r.stencil_reference), (4, 5));
            assert_eq!((r.stencil_compare_mask, r.stencil_write_mask), (6, 7));
            assert_eq!(
                list(r.others, r.other_count as usize),
                [1 << 63 | 6, 1 << 63 | 7]
            );
        }
        0
    }
    extern "C" fn move_pixels(request: *mut DrawRequest) -> u32 {
        // SAFETY: as above.
        unsafe {
            let r = &mut *request;
            if r.operation == MARKS {
                assert_eq!((r.pixels_length, r.target), (1024, 0));
                r.pixels.add(8).cast::<u32>().write(9);
                return 0;
            }
            if r.operation == PASSED {
                r.passed = 6;
                return 0;
            }
            if r.operation == FORGET {
                return 0;
            }
            assert_eq!(r.marks, 0);
            if r.operation == DRAW && r.target == 0 {
                assert_eq!((r.depth, r.other_count), (1 << 63 | 9, 0));
                return 3;
            }
            assert_eq!((r.target, r.region), (1 << 63 | 4, [1, 2, 3, 4]));
            assert_eq!((r.format, r.size), (HostFormat::Bgra8 as u32, [9, 8]));
            if r.operation == DRAW {
                return 4;
            }
            if r.operation == FILL {
                let texel = std::slice::from_raw_parts(r.pixels, r.pixels_length as usize);
                assert_eq!(texel, [1, 2, 3, 4]);
                return 0;
            }
            if r.operation == COPY {
                assert_eq!((r.pixels_length, r.other_count), (0, 1));
                assert_eq!(*r.others, 1 << 63 | 6);
                return 0;
            }
            assert_eq!(r.pixels_length, 16);
            match r.operation {
                UPLOAD => assert_eq!(*r.pixels.add(15), 7),
                operation => {
                    assert_eq!(operation, READ);
                    *r.pixels.add(15) = 42;
                }
            }
        }
        0
    }
    extern "C" fn fail(_: *mut DrawRequest) -> u32 {
        1
    }
    #[test]
    fn a_draw_crosses_the_boundary_unchanged() {
        let program = HostProgram::from_code(77, vec![1, 2, 3], vec![4, 5], vec![0]);
        let vertices: Vec<f32> = (0u8..24).map(f32::from).collect();
        let image = |id: u64| HostImage {
            id: 1 << 63 | id,
            format: HostFormat::Bgra8,
            size: [9, 8],
        };
        let target = image(4);
        let mut others = [image(6), image(7)];
        others[0].format = HostFormat::R16f;
        let depth = HostImage {
            id: 1 << 63 | 9,
            format: HostFormat::Depth24Stencil8,
            size: [16, 8],
        };
        let sampled = HostTexture {
            texels: vec![],
            images: [5, 8].map(|id| std::rc::Rc::new(image(id))).to_vec(),
            ..texture(20)
        };
        let textures = [texture(0), texture(10), sampled];
        let draw = HostDraw {
            program: &program,
            targets: &[&target, &others[0], &others[1]],
            storage: &[],
            size: target.size,
            depth: Some(HostDepth {
                image: &depth,
                function: 3,
                write: true,
                stencil: Some(HostStencil {
                    operations: [0, 1, 2],
                    function: 4,
                    reference: 5,
                    compare_mask: 6,
                    write_mask: 7,
                }),
            }),
            region: [1, 2, 3, 4],
            scissor: [5, 6, 7, 8],
            blends: &[
                Some(HostBlend {
                    factors: [
                        HostFactor::SourceAlpha,
                        HostFactor::InverseSourceAlpha,
                        HostFactor::Zero,
                        HostFactor::One,
                    ],
                    kept: 0b1001,
                }),
                None,
                Some(HostBlend {
                    factors: [
                        HostFactor::One,
                        HostFactor::Zero,
                        HostFactor::Zero,
                        HostFactor::Zero,
                    ],
                    kept: 0,
                }),
            ],
            vertices: &vertices,
            geometry: None,
            banks: &[vec![7], vec![8, 9]],
            textures: &textures,
            load: true,
            count: false,
        };
        let mut device = DrawDevice::new(inspect);
        for _ in 0..2 {
            assert_eq!(device.draw(&draw), Ok(()));
        }
        // The same texels keep their name; different ones never share it.
        KEYS.with_borrow(|k| {
            assert_eq!(k[0], k[1]);
            assert!(k[0][0] != k[0][1] && !k[0].contains(&0));
        });
        let mut device = DrawDevice::new(fail);
        for _ in 0..MAX_FAILURES {
            assert_eq!(device.draw(&draw), Err("device-error"));
        }
        assert_eq!(device.draw(&draw), Err("device-disabled"));
        let mut device = DrawDevice::new(move_pixels);
        let mut rows = [7; 16];
        device.upload(&target, draw.region, &rows).unwrap();
        device.read(&target, draw.region, &mut rows).unwrap();
        device
            .fill(&target, draw.region, &[1, 2, 3, 4], u32::MAX)
            .unwrap();
        device.copy(&image(6), &target, draw.region).unwrap();
        assert_eq!(rows[14..], [7, 42]);
        let mut words = [0; 256];
        device.marks(&mut words).unwrap();
        assert_eq!(words[..4], [0, 0, 9, 0]);
        assert_eq!((device.passed(), device.forget_passed()), (Ok(6), Ok(())));
        assert_eq!(device.draw(&draw), Err("device-program"));
        let draw = HostDraw {
            targets: &[],
            blends: &[],
            ..draw
        };
        assert_eq!(device.draw(&draw), Err("device-format"));
        // A line of the device's source stays with its refusal.
        let named = refusal("device-limit", 842);
        assert_eq!(named, "device-limit-L842");
        assert!(std::ptr::eq(named, refusal("device-limit", 842)));
        assert_eq!(refusal("device-limit", 0), "device-limit");
        // So does the number of a format, above one for none.
        assert_eq!(
            refusal("device-format", 13 << 16 | 842),
            "device-format-L842-F12"
        );
    }
    extern "C" fn inspect_geometry(request: *mut DrawRequest) -> u32 {
        // SAFETY: as above.
        unsafe {
            use std::slice::from_raw_parts as list;
            let r = &*request;
            // Two attributes of three vertices, and two vectors handed on.
            assert_eq!((r.vertex_count, r.varyings, r.raw), (3, 1, 3));
            assert_eq!((r.cull, r.clockwise, r.clamp), (2, 1, 1));
            assert_eq!(r.vertex_textures, 7);
            let indices = list(r.indices, r.index_count as usize);
            assert_eq!(indices, [0, 1, 2, 2, 1, 0]);
            assert_eq!(*r.vertices.cast::<u32>().add(23), 0xffff_ffe8);
        }
        0
    }
    #[test]
    fn raw_vertices_cross_the_boundary_unchanged() {
        let program = HostProgram::from_code(78, vec![1], vec![2], vec![0, 3]);
        let image = HostImage {
            id: 1 << 63 | 40,
            format: HostFormat::Rgba8,
            size: [4, 4],
        };
        // Not floats that survive arithmetic.
        let words: Vec<u32> = (0..24).map(|v: u32| !v).collect();
        let draw = HostDraw {
            program: &program,
            targets: &[&image],
            storage: &[],
            size: image.size,
            depth: None,
            region: [0, 0, 4, 4],
            scissor: [0, 0, 4, 4],
            blends: &[None],
            vertices: &[],
            geometry: Some(HostGeometry {
                words: &words,
                attributes: 2,
                indices: &[0, 1, 2, 2, 1, 0],
                cull: 2,
                clockwise: true,
                clamp: true,
                textures: 7,
            }),
            banks: &[],
            textures: &[],
            load: true,
            count: false,
        };
        assert_eq!(DrawDevice::new(inspect_geometry).draw(&draw), Ok(()));
    }
    #[test]
    fn the_c_layout_is_fixed() {
        assert_eq!(std::mem::size_of::<DrawTexture>(), 104);
        assert_eq!(std::mem::size_of::<DrawStorage>(), 24);
        assert_eq!(std::mem::size_of::<DrawRequest>(), 328);
        assert_eq!(std::mem::offset_of!(DrawRequest, passed), 320);
    }
}
