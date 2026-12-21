use emulator_gpu::*;
use emulator_memory::{AddressSpace, Permissions};
struct Rig {
    cpu: AddressSpace,
    gpu: GpuAddressSpace,
}
impl Rig {
    fn new() -> Self {
        let mut cpu = AddressSpace::with_limit(12288);
        cpu.map(0x1000, vec![0; 4096], Permissions::READ_WRITE)
            .unwrap();
        cpu.map(0x3000, vec![0x55; 64], Permissions::READ_WRITE)
            .unwrap();
        let mut gpu = GpuAddressSpace::new(12288).unwrap();
        gpu.map(
            GpuVa(1 << 32),
            cpu.pin(0x1000, 4096, Permissions::READ).unwrap(),
        )
        .unwrap();
        gpu.map(
            GpuVa(2 << 32),
            cpu.pin(0x3000, 64, Permissions::READ_WRITE).unwrap(),
        )
        .unwrap();
        Self { cpu, gpu }
    }
    fn prepare(&mut self, methods: &[(u32, u32)]) -> Result<PreparedSubmission, ExecutionError> {
        let bytes: Vec<_> = methods
            .iter()
            .flat_map(|(m, v)| [0x20010000 | (m / 4), *v])
            .flat_map(u32::to_le_bytes)
            .collect();
        self.cpu.write(0x1000, &bytes).unwrap();
        let entries: Vec<_> = [0_u32, 1 | ((bytes.len() as u32 / 4) << 10)]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect();
        let mut q = SubmissionQueue::new(&self.gpu, QueueLimits::default()).unwrap();
        let id = q.submit(&self.gpu, &entries).unwrap();
        q.prepare_front(&self.gpu, id, ExecutionLimits::default())
    }
    fn pixels(&self) -> [u8; 64] {
        let mut v = [0; 64];
        self.cpu.read(0x3000, &mut v).unwrap();
        v
    }
}
fn clear() -> Vec<(u32, u32)> {
    vec![
        (0, MAXWELL_B),
        (0x800, 2),
        (0x804, 0),
        (0x808, 16),
        (0x80c, 4),
        (0x810, RGBA8_UNORM),
        (0x814, 0x1000),
        (0x818, 1),
        (0x81c, 0),
        (0x820, 0),
        (0xff4, 4 << 16),
        (0xff8, 4 << 16),
        (0x10f8, 0),
        (0xd80, 1_f32.to_bits()),
        (0xd84, 0),
        (0xd88, 0),
        (0xd8c, 1_f32.to_bits()),
        (0x19d0, 0x3c),
    ]
}
#[test]
fn clear_preparation_is_cancelable_and_pins_original_backing_after_cpu_reuse() {
    let mut r = Rig::new();
    let work = r.prepare(&clear()).unwrap();
    assert_eq!(work.color_clears().len(), 1);
    assert_eq!(work.stats().cleared_bytes, 64);
    assert_eq!(r.pixels(), [0x55; 64]);
    drop(work);
    assert_eq!(r.pixels(), [0x55; 64]);
    let work = r.prepare(&clear()).unwrap();
    r.cpu.unmap(0x3000, 64).unwrap();
    r.cpu
        .map(0x3000, vec![9; 64], Permissions::READ_WRITE)
        .unwrap();
    work.commit();
    assert_eq!(r.pixels(), [9; 64]);
    let mut old = [0; 64];
    r.gpu.read(GpuVa(2 << 32), &mut old).unwrap();
    for pixel in old.chunks_exact(4) {
        assert_eq!(pixel, [255, 0, 0, 255]);
    }
}
#[test]
fn mixed_clear_dma_and_masked_write_execute_in_original_method_order() {
    let mut r = Rig::new();
    let mut m = clear();
    m.extend([
        (0x10f8, 0x10),
        (0xd6c, 1 << 16),
        (0xd70, 1 << 16),
        (0xd84, 1_f32.to_bits()),
        (0x19d0, 8),
    ]);
    // Switch class, copy the newly yellow pixel to the final pixel.
    m.extend([
        (0, MAXWELL_DMA_COPY_A),
        (0x400, 2),
        (0x404, 0),
        (0x408, 2),
        (0x40c, 60),
        (0x418, 4),
        (0x300, LINEAR_DMA_LAUNCH),
    ]);
    let stats = r.prepare(&m).unwrap().commit().1;
    assert_eq!((stats.clear_launches, stats.copy_launches), (2, 1));
    let p = r.pixels();
    assert_eq!(&p[..4], &[255, 255, 0, 255]);
    assert_eq!(&p[60..], &p[..4]);
    assert_eq!(&p[4..8], &[255, 0, 0, 255]);
}
#[test]
fn late_hole_and_shared_execution_budget_cancel_every_planned_row() {
    let mut r = Rig::new();
    let mut m = clear();
    m.extend([(0x804, 60), (0x19d0, 0x3c)]);
    assert!(matches!(r.prepare(&m), Err(ExecutionError::Memory(_))));
    assert_eq!(r.pixels(), [0x55; 64]);
    let mut m = clear();
    m.extend(std::iter::repeat_n((0x19d0, 0x3c), 64));
    assert!(matches!(r.prepare(&m), Err(ExecutionError::Capacity)));
    assert_eq!(r.pixels(), [0x55; 64]);
}
#[test]
fn render_write_ranges_exclude_scissored_bytes_and_padding() {
    let mut r = Rig::new();
    let mut m = clear();
    // Replace the full clear by a one-pixel rectangular clear.
    m.pop();
    m.extend([
        (0xd6c, (2 << 16) | 1),
        (0xd70, (2 << 16) | 1),
        (0x10f8, 0x10),
        (0x19d0, 0x3c),
    ]);
    let work = r.prepare(&m).unwrap();
    assert_eq!(work.write_ranges().map(|v| v.length).sum::<usize>(), 4);
    assert_eq!(work.color_clears()[0].rect, [1, 1, 2, 2]);
    work.commit();
    let mut expected = [0x55; 64];
    expected[20..24].copy_from_slice(&[255, 0, 0, 255]);
    assert_eq!(r.pixels(), expected);
}

#[test]
fn viewport_clear_intersects_scissor_and_preserves_other_pixels() {
    let mut rig = Rig::new();
    let mut methods = clear();
    let launch = methods.pop().unwrap();
    methods.extend([
        (0x10f8, 0x1111),
        (0xd6c, 4 << 16),
        (0xd70, 3 << 16),
        (0xe00, 1),
        (0xe04, 3 << 16),
        (0xe08, 4 << 16),
        (0xc00, 1 | (2 << 16)),
        (0xc04, 2 | (0xffff << 16)),
        launch,
    ]);
    let work = rig.prepare(&methods).unwrap();
    assert_eq!(work.color_clears()[0].rect, [1, 2, 3, 3]);
    work.commit();
    let mut expected = [0x55; 64];
    expected[36..44].copy_from_slice(&[255, 0, 0, 255].repeat(2));
    assert_eq!(rig.pixels(), expected);
}

#[test]
fn viewport_clear_requires_both_axes_and_rejects_reserved_bits() {
    let mut rig = Rig::new();
    let mut methods = clear();
    let launch = methods.pop().unwrap();
    methods.extend([(0x10f8, 0x1000), (0xc00, 4 << 16), launch]);
    assert!(rig.prepare(&methods).is_err());
    methods.pop();
    methods.extend([(0xc04, 0), (0x10f8, 0x1002), launch]);
    assert!(rig.prepare(&methods).is_err());
    methods.pop();
    methods.extend([(0x10f8, 0x1000), launch]);
    rig.prepare(&methods).unwrap().commit();
    assert_eq!(rig.pixels(), [0x55; 64]);
}

#[test]
fn secondary_clips_and_scissors_do_not_override_slot_zero() {
    let mut rig = Rig::new();
    let mut methods = clear();
    let launch = methods.pop().unwrap();
    for slot in 1..16 {
        for base in [0xc00, 0xc04, 0xc08, 0xc0c, 0xe00, 0xe04, 0xe08] {
            methods.push((base + slot * 16, 0));
        }
    }
    methods.push(launch);
    assert_eq!(rig.prepare(&methods).unwrap().stats().cleared_bytes, 64);
    methods.insert(1, (0xe1c, 0));
    assert!(rig.prepare(&methods).is_err());
    assert_eq!(rig.pixels(), [0x55; 64]);
}

#[test]
fn full_tiled_clear_uses_physical_pixels_without_touching_padding() {
    let mut rig = Rig::new();
    // Use the tail of a distinct allocation for a two-GOB high block.
    rig.cpu
        .map(0x5000, vec![0x55; 1536], Permissions::READ_WRITE)
        .unwrap();
    rig.gpu
        .map(
            GpuVa(3 << 32),
            rig.cpu.pin(0x5000, 1536, Permissions::READ_WRITE).unwrap(),
        )
        .unwrap();
    let mut methods = clear();
    methods.pop();
    methods.extend([
        (0x346c, 1),
        (0x800, 3),
        (0x808, 16),
        (0x80c, 16),
        (0x814, 0x10),
        (0xff4, 16 << 16),
        (0xff8, 16 << 16),
        (0x19d0, 4),
    ]);
    let work = rig.prepare(&methods).unwrap();
    assert_eq!(work.color_clears()[0].block_height, Some(2));
    assert_eq!(work.stats().cleared_bytes, 1024);
    work.commit();
    let mut pixels = [0; 1536];
    rig.cpu.read(0x5000, &mut pixels).unwrap();
    assert_eq!(pixels[..1024], [255, 0x55, 0x55, 0x55].repeat(256));
    assert_eq!(pixels[1024..], [0x55; 512]);
    methods.pop();
    for invalid in [
        (0x808, 15),
        (0xff4, 17 << 16),
        (0x814, 0x101),
        (0x814, 0x60),
        (0x804, 4),
    ] {
        let mut bad = methods.clone();
        bad.extend([invalid, (0x19d0, 0x3c)]);
        assert!(rig.prepare(&bad).is_err());
    }
}

#[test]
fn tiled_scissored_clear_matches_independent_pixel_addresses() {
    let mut r = Rig::new();
    r.cpu
        .map(0x5000, vec![0x55; 4096], Permissions::READ_WRITE)
        .unwrap();
    r.gpu
        .map(
            GpuVa(3 << 32),
            r.cpu.pin(0x5000, 4096, Permissions::READ_WRITE).unwrap(),
        )
        .unwrap();
    let mut m = clear();
    m.pop();
    m.extend([
        (0x800, 3),
        (0x808, 19),
        (0x80c, 17),
        (0x814, 0x10),
        (0x81c, 1024),
        (0xff4, 19 << 16),
        (0xff8, 17 << 16),
        (0x10f8, 0x100),
        (0xe00, 1),
        (0xe04, 3 | (18 << 16)),
        (0xe08, 1 | (17 << 16)),
        (0x19d0, 0x3c),
    ]);
    let mut bad = m.clone();
    bad.extend([(0x804, 4096), (0x19d0, 0x3c)]);
    assert!(matches!(r.prepare(&bad), Err(ExecutionError::Memory(_))));
    let mut actual = [0; 4096];
    r.cpu.read(0x5000, &mut actual).unwrap();
    assert_eq!(actual, [0x55; 4096]);
    let work = r.prepare(&m).unwrap();
    assert_eq!(work.stats().cleared_bytes, 15 * 16 * 4);
    work.commit();
    let mut expected = [0x55; 4096];
    for y in 1..17 {
        for x in 3..18 {
            let pos = (y / 16) * 2048
                + (x / 16) * 1024
                + ((y / 8) % 2) * 512
                + ((x / 8) % 2) * 256
                + ((y / 2) % 4) * 64
                + ((x / 4) % 2) * 32
                + (y % 2) * 16
                + (x % 4) * 4;
            expected[pos..pos + 4].copy_from_slice(&[255, 0, 0, 255]);
        }
    }
    r.cpu.read(0x5000, &mut actual).unwrap();
    assert!(actual == expected);
}

#[test]
fn clear_is_independent_of_vertex_and_blend_state_but_draw_still_fails() {
    let mut r = Rig::new();
    let mut m = clear();
    let launch = m.pop().unwrap();
    m.push((0xe00, 0));
    m.extend([
        (0x1880, 1),
        (0x1d00, 3),
        (0x1e04, 4),
        (0x1f04, 5),
        (0x2410, 6),
        launch,
    ]);
    assert_eq!(r.prepare(&m).unwrap().stats().cleared_bytes, 64);
    m.extend([(0x1214, 0), (0x2044, 0), (0, MAXWELL_B), (0x2040, 0x11)]);
    assert!(matches!(
        r.prepare(&m),
        Err(ExecutionError::UnmodelledState {
            operation: "draw",
            ..
        })
    ));
    let profile = last_draw_profile();
    assert_eq!(profile["unknown"], 0);
    assert_eq!(profile["prepared-color"], 1);
    assert_eq!(profile["instancing"], 1);
    assert_eq!(profile["missing-vertex"], 1);
    assert_eq!(profile["linear-target"], 1);
    assert!(last_clear_profile().is_empty());
    assert_eq!(profile["later-vertex-program"], 1);
    assert!(!profile.contains_key("later-vertex-control"));
    m.truncate(m.len() - 4);
    m.push((0x1e1c, 0));
    assert!(matches!(
        r.prepare(&m),
        Err(ExecutionError::UnmodelledState {
            operation: "batch",
            ..
        })
    ));
    assert_eq!(r.pixels(), [0x55; 64]);
}

#[test]
fn volume_clear_selects_one_half_float_slice_and_preserves_neighbors() {
    let mut r = Rig::new();
    r.cpu
        .map(0x5000, vec![0x55; 4096], Permissions::READ_WRITE)
        .unwrap();
    r.gpu
        .map(
            GpuVa(3 << 32),
            r.cpu.pin(0x5000, 4096, Permissions::READ_WRITE).unwrap(),
        )
        .unwrap();
    let mut m = clear();
    m.retain(|(o, _)| !matches!(*o, 0x820 | 0x19d0));
    m.extend([
        (0x800, 3),
        (0x808, 33),
        (0x80c, 8),
        (0x810, R16_FLOAT),
        (0x814, 0x10100),
        (0x818, 4),
        (0x81c, 1024),
        (0xff4, 33 << 16),
        (0xff8, 8 << 16),
        (0xd80, (-1.5f32).to_bits()),
        (0x19d0, 0x3c | (3 << 10)),
    ]);
    let work = r.prepare(&m).unwrap();
    assert_eq!(work.stats().cleared_bytes, 33 * 8 * 2);
    work.commit();
    let mut actual = [0; 4096];
    r.cpu.read(0x5000, &mut actual).unwrap();
    let mut expected = [0x55; 4096];
    expected[2560..3072].copy_from_slice(&[0, 0xbe].repeat(256));
    for y in 0..8 {
        let offset = 3584 + (y / 2) * 64 + (y % 2) * 16;
        expected[offset..offset + 2].copy_from_slice(&[0, 0xbe]);
    }
    assert!(actual == expected);
    m.pop();
    m.push((0x19d0, 4 | (4 << 10)));
    assert!(r.prepare(&m).is_err());
}

#[test]
fn clear_mrt_formats_write_only_selected_attachment() {
    for (format, pixel) in [
        (R8_UNORM, vec![255]),
        (RG16_SNORM, vec![255, 127, 1, 128]),
        (
            RGB11_FLOAT,
            (0x3c0u32 | (0x1c0 << 22)).to_le_bytes().to_vec(),
        ),
        (RGBA16_FLOAT, vec![0, 60, 0, 188, 0, 56, 0, 60]),
    ] {
        let mut rig = Rig::new();
        let mut methods = clear();
        methods.pop();
        methods.extend([
            (0x900, 2),
            (0x904, 32),
            (0x908, 16),
            (0x90c, 1),
            (0x910, format),
            (0x914, 0x1000),
            (0x918, 1),
            (0x91c, 0),
            (0x920, 0),
            (0xff4, 2 << 16),
            (0xff8, 1 << 16),
            (0xd84, (-1f32).to_bits()),
            (0xd88, 0.5f32.to_bits()),
            (0x19d0, (4 << 6) | 0x3c),
        ]);
        let work = rig.prepare(&methods).unwrap();
        assert_eq!(work.stats().cleared_bytes, pixel.len() * 2);
        work.commit();
        let mut expected = [0x55; 64];
        expected[32..32 + pixel.len() * 2].copy_from_slice(&pixel.repeat(2));
        assert_eq!(rig.pixels(), expected);
        methods.push((0x19d0, (8 << 6) | 0x3c));
        assert!(rig.prepare(&methods).is_err());
    }
}

#[test]
fn refused_batch_profile_is_isolated_and_stops_at_object_rebind() {
    let mut rig = Rig::new();
    let mut m = clear();
    m.insert(1, (0x32fc, 0));
    m.extend([
        (0x19d0, 1),
        (0x19d0, 0x7c),
        (0x1214, 0x40030000),
        (0x810, 0),
        (0x19d0, 0x3c),
        (0x17e0, 6),
        (0, MAXWELL_B),
        (0x19d0, 0x3c),
        (0x1214, 0x40030000),
    ]);
    assert!(rig.prepare(&m).is_err());
    let later = last_draw_profile();
    for key in [
        "later-rgba8",
        "later-color-disabled",
        "later-three-vertices",
        "later-six-vertices",
    ] {
        assert_eq!(later[key], 1);
    }
    let profile = last_clear_profile();
    assert_eq!(profile.len(), 4);
    for key in ["planned", "depth-missing", "missing-target", "disabled"] {
        assert_eq!(profile[key], 1);
    }
    assert_eq!(rig.pixels(), [0x55; 64]);
}

#[test]
fn only_single_slice_clear_can_infer_omitted_array_base() {
    let mut r = Rig::new();
    let mut m = clear();
    m.retain(|(o, _)| *o != 0x820);
    assert_eq!(r.prepare(&m).unwrap().stats().cleared_bytes, 64);
    m.pop();
    for (third, flags, base) in [(2, 0x3c, None), (1, 0x43c, None), (1, 0x3c, Some(1))] {
        let mut bad = m.clone();
        bad.push((0x818, third));
        if let Some(base) = base {
            bad.push((0x820, base));
        }
        bad.push((0x19d0, flags));
        assert!(r.prepare(&bad).is_err());
    }
    assert_eq!(r.pixels(), [0x55; 64]);
}

#[test]
fn tiled_volume_clip_preserves_physical_plane_stride() {
    let mut r = Rig::new();
    r.cpu
        .map(0x5000, vec![0x55; 4096], Permissions::READ_WRITE)
        .unwrap();
    r.gpu
        .map(
            GpuVa(3 << 32),
            r.cpu.pin(0x5000, 4096, Permissions::READ_WRITE).unwrap(),
        )
        .unwrap();
    let mut m = clear();
    m.pop();
    m.extend([
        (0x800, 3),
        (0x80c, 9),
        (0x814, 0x10000),
        (0x818, 2),
        (0xff4, 16 << 16),
    ]);
    for rows in [0, 10] {
        m.extend([(0xff8, rows << 16), (0x19d0, 0x43c)]);
        assert!(r.prepare(&m).is_err());
        m.truncate(m.len() - 2);
    }
    m.extend([(0xff8, 8 << 16), (0x19d0, 0x43c)]);
    let work = r.prepare(&m).unwrap();
    assert_eq!(work.color_clears()[0].rect, [0, 0, 16, 8]);
    work.commit();
    let mut actual = [0; 4096];
    r.cpu.read(0x5000, &mut actual).unwrap();
    let mut expected = [0x55; 4096];
    expected[1024..1536].copy_from_slice(&[255, 0, 0, 255].repeat(128));
    assert!(actual == expected);
}

#[test]
fn tiled_depth_clear_crosses_blocks_and_rolls_back_on_late_failure() {
    let mut r = Rig::new();
    r.cpu
        .map(0x5000, vec![0x55; 4096], Permissions::READ_WRITE)
        .unwrap();
    r.gpu
        .map(
            GpuVa(3 << 32),
            r.cpu.pin(0x5000, 4096, Permissions::READ_WRITE).unwrap(),
        )
        .unwrap();
    let mut m = vec![
        (0, MAXWELL_B),
        (0xfe0, 3),
        (0xfe4, 0),
        (0xfe8, 10),
        (0xfec, 16),
        (0xff0, 0),
        (0x1228, 18),
        (0x122c, 17),
        (0x1230, 1),
        (0x7f8, 0),
        (0x1208, 0),
        (0x1538, 1),
        (0x179c, 0),
        (0x19bc, 0),
        (0xff4, 18 << 16),
        (0xff8, 17 << 16),
        (0x10f8, 16),
        (0xd6c, 15 | (18 << 16)),
        (0xd70, 7 | (17 << 16)),
        (0xd90, 0.5f32.to_bits()),
        (0x19d0, 1),
    ];
    let mut padded = m.clone();
    padded.retain(|(o, _)| !matches!(o, 0x7f8 | 0x1208 | 0x179c));
    padded.pop();
    padded.extend([(0x1228, 32), (0x122c, 32), (0x19d0, 1)]);
    let plan = r.prepare(&padded).unwrap();
    assert_eq!(plan.depth_clears()[0].rect, [15, 7, 18, 17]);
    assert_eq!(plan.stats().cleared_bytes, 120);
    drop(plan);
    for (field, v) in [
        (0x1208, 1),
        (0x179c, 1),
        (0x7f8, 1),
        (0xff4, 33 << 16),
        (0xff8, 0),
    ] {
        padded.extend([(field, v), (0x19d0, 1)]);
        assert!(r.prepare(&padded).is_err());
        padded.truncate(padded.len() - 2);
    }
    for bad in [1, 0x60, 0x100] {
        m.extend([(0xfec, bad), (0x19d0, 1)]);
        assert!(r.prepare(&m).is_err());
        m.truncate(m.len() - 2);
    }
    let mut rejected = m.clone();
    rejected.insert(1, (0x32fc, 0));
    rejected.extend([(0x1230, 2), (0x19d0, 1), (0xfe8, 0x13), (0x19d0, 1)]);
    assert!(r.prepare(&rejected).is_err());
    let profile = last_clear_profile();
    assert_eq!(profile["depth-planned"], 1);
    assert_eq!(profile["depth-array"], 1);
    assert_eq!(profile["depth-z16"], 1);
    let mut actual = [0; 4096];
    r.cpu.read(0x5000, &mut actual).unwrap();
    assert!(actual == [0x55; 4096]);
    let work = r.prepare(&m).unwrap();
    assert_eq!(work.stats().cleared_bytes, 120);
    work.commit();
    let mut expected = [0x55; 4096];
    for y in 7..17 {
        for x in 15..18 {
            let at = y / 16 * 2048
                + x / 16 * 1024
                + (y % 16) / 8 * 512
                + (x % 16) / 8 * 256
                + (y % 8) / 2 * 64
                + (x % 8) / 4 * 32
                + y % 2 * 16
                + x % 4 * 4;
            expected[at..at + 4].copy_from_slice(&0.5f32.to_le_bytes());
        }
    }
    r.cpu.read(0x5000, &mut actual).unwrap();
    assert!(actual == expected);
}

#[test]
fn srgb_write_converts_only_enabled_rgb_and_requires_unambiguous_mode() {
    for (format, mode, expected) in [
        (RGBA8_SRGB, 1, [188, 0x55, 10, 128]),
        (BGRA8_SRGB, 1, [10, 0x55, 188, 128]),
        (RGBA8_SRGB, 0, [128, 0x55, 1, 128]),
    ] {
        let mut r = Rig::new();
        let mut m = clear();
        m.pop();
        m.extend([
            (0x810, format),
            (0xd80, 0.5f32.to_bits()),
            (0xd88, 0.003f32.to_bits()),
            (0xd8c, 0.5f32.to_bits()),
            (0x19d0, 0x34),
        ]);
        assert!(r.prepare(&m).is_err());
        m.insert(m.len() - 1, (0x15b8, 2));
        assert!(r.prepare(&m).is_err());
        m.pop();
        m.pop();
        m.extend([(0x15b8, mode), (0x19d0, 0x34)]);
        r.prepare(&m).unwrap().commit();
        assert_eq!(r.pixels().as_slice(), expected.repeat(16));
    }
    let mut r = Rig::new();
    let mut m = clear();
    m.insert(1, (0x810, RGBA8_SRGB));
    m.retain(|&pair| pair != (0x810, RGBA8_UNORM));
    r.prepare(&m).unwrap().commit();
    assert_eq!(&r.pixels()[..4], &[255, 0, 0, 255]);
}

#[test]
fn packed_depth_clear_preserves_stencil_and_uses_prior_writes() {
    for (format, expected) in [(0x14, [0x55, 0, 0, 128]), (0x16, [0, 0, 128, 0x55])] {
        let mut r = Rig::new();
        let mut m = vec![
            (0, MAXWELL_B),
            (0xfe0, 2),
            (0xfe4, 0),
            (0xfe8, format),
            (0xfec, 0),
            (0xff0, 0),
            (0x1228, 4),
            (0x122c, 2),
            (0x1230, 1),
            (0x7f8, 0),
            (0x1208, 0),
            (0x1538, 1),
            (0x179c, 0),
            (0x19bc, 0),
            (0xff4, 4 << 16),
            (0xff8, 2 << 16),
            (0x10f8, 0),
            (0xdbc, 0x30001),
            (0xda8, 0x31),
            (0xd94, 1),
            (0xde0, 1),
            (0xda0, 0xfd), // stencil clear value must not affect depth-only clears
            (0xd90, 0.5f32.to_bits()),
            (0x19d0, 1),
        ];
        for bad in [
            (0xdbc, 2),
            (0xdbc, 0x40000),
            (0xda8, 2),
            (0xda0, 256),
            (0xd94, 2),
            (0xde0, 2),
            (0x19d0, 7),
        ] {
            m.push(bad);
            assert!(r.prepare(&m).is_err());
            assert_eq!(r.pixels(), [0x55; 64]);
            m.pop();
        }
        let mut masked_out = m.clone();
        masked_out.pop();
        masked_out.extend([(0x10f8, 1), (0x139c, 0), (0x19d0, 2)]);
        let zero = r.prepare(&masked_out).unwrap();
        assert_eq!(zero.stats().cleared_bytes, 0);
        assert_eq!(zero.write_ranges().count(), 0);
        zero.commit();
        let mut both = m.clone();
        both.pop();
        both.extend([(0x10f8, 1), (0x19d0, 3)]);
        assert!(r.prepare(&both).is_err()); // no mask
        both.pop();
        both.extend([(0x139c, 0xf), (0x19d0, 3)]);
        r.prepare(&both).unwrap().commit();
        let mut combined = expected;
        let byte = if format == 0x14 { 0 } else { 3 };
        combined[byte] = 0x5d;
        assert_eq!(&r.pixels()[..32], combined.repeat(8));
        both.retain(|(o, _)| !matches!(*o, 0xd90 | 0x19d0));
        both.extend([(0x10f8, 0), (0x19d0, 2)]);
        r.prepare(&both).unwrap().commit();
        combined[byte] = 0xfd;
        assert_eq!(&r.pixels()[..32], combined.repeat(8));
        r.cpu.write(0x3000, &[0x55; 64]).unwrap();
        let work = r.prepare(&m).unwrap();
        assert_eq!(work.stats().cleared_bytes, 32);
        assert_eq!(r.pixels(), [0x55; 64]);
        work.commit();
        assert_eq!(&r.pixels()[..32], expected.repeat(8));
        assert_eq!(&r.pixels()[32..], &[0x55; 32]);
        m.extend([
            (0xfe8, if format == 0x14 { 0x16 } else { 0x14 }),
            (0xd90, 0),
            (0x19d0, 1),
        ]);
        r.cpu.write(0x3000, &[0xff; 64]).unwrap();
        r.prepare(&m).unwrap().commit();
        let projected = if format == 0x14 {
            [0, 0, 0, 128]
        } else {
            [0, 0, 0, 0]
        };
        assert_eq!(&r.pixels()[..32], projected.repeat(8));
    }
}

#[test]
fn unsigned_byte_clear_takes_low_bits_and_requires_red() {
    let mut r = Rig::new();
    let mut m = clear();
    m.pop();
    m.extend([
        (0x810, R8_UINT),
        (0xd80, 0xdead_bec5),
        (0xd84, u32::MAX),
        (0x19d0, 0x3c),
    ]);
    let mut invalid = m.clone();
    invalid.extend([(0xd80, 256), (0x19d0, 8)]);
    assert!(r.prepare(&invalid).is_err());
    assert_eq!(r.pixels(), [0x55; 64]);
    r.prepare(&m).unwrap().commit();
    for row in r.pixels().chunks_exact(16) {
        assert_eq!(&row[..4], &[197; 4]);
        assert_eq!(&row[4..], &[0x55; 12]);
    }
}

#[test]
fn tegra_setup_preserves_clear_and_rejects_unrecognized_or_incomplete_state() {
    let mut r = Rig::new();
    let setup = [
        (0x16a8, 0x30003),
        (0x1794, 0x20002),
        (0x150, 0x49000000),
        (0x154, 0x49000001),
        (0xf60, 0),
        (0xf64, 0x800080),
        (0xf64, 0x400020),
        (0xf74, 0x03ff_fff1),
        (0xf78, 0x70),
        (0xf68, 0x1109),
        (0xf6c, 0x08080202),
        (0xf70, 0x80001),
        (0x1108, 31),
        (0x10e8, 0x003f_003f),
        (0x111c, 1),
        (0x1144, 1),
        (0x11fc, 0x11),
        (0x15b4, 0),
    ];
    for i in 0..setup.len() {
        let mut invalid = setup;
        invalid[i].1 ^= 0x80000000;
        let mut m = clear();
        m.splice(1..1, invalid);
        assert!(r.prepare(&m).is_err());
    }
    for next in [None, Some((0, MAXWELL_B)), Some((0x19d0, 60))] {
        let mut m = clear();
        m.push(setup[2]);
        m.extend(next);
        assert!(r.prepare(&m).is_err());
    }
    assert_eq!(r.pixels(), [0x55; 64]);
    let mut m = clear();
    m.splice(1..1, setup);
    r.prepare(&m).unwrap().commit();
    assert_eq!(r.pixels().as_slice(), [255, 0, 0, 255].repeat(16));
}

#[test]
fn zcull_region_only_invalidates_metadata_and_invalid_controls_roll_back() {
    let mut r = Rig::new();
    let mut m = vec![
        (0, MAXWELL_B),
        (0x2e8, 0x0fff_fff1),
        (0x7c0, 16),
        (0x7c4, 32),
        (0x7c8, 2),
        (0x7cc, 1),
        (0x7e0, 0x10002),
        (0x7e4, 1),
        (0x15c8, 12),
        (0x15fc, 10),
        (0x1600, 20),
        (0x12c8, 0x1f_ffff),
    ];
    let work = r.prepare(&m).unwrap();
    assert_eq!(work.stats().cleared_bytes, 0);
    assert_eq!(work.write_ranges().count(), 0);
    work.commit();
    assert_eq!(r.pixels(), [0x55; 64]);
    m.extend_from_slice(&clear()[1..]);
    for bad in [
        (0x2e8, 2),
        (0x7cc, 65536),
        (0x15c8, 13),
        (0x12c8, 1 << 21),
        (0x1464, 0),
        (0x1500, 0),
    ] {
        m.push(bad);
        assert!(
            matches!(r.prepare(&m), Err(ExecutionError::UnsupportedMethod {offset, ..}) if offset == bad.0)
        );
        assert_eq!(r.pixels(), [0x55; 64]);
        m.pop();
    }
    m.push((0x12c8, 0x11));
    let work = r.prepare(&m).unwrap();
    assert_eq!(work.stats().cleared_bytes, 64);
    work.commit();
    for pixel in r.pixels().chunks_exact(4) {
        assert_eq!(pixel, [255, 0, 0, 255]);
    }
}

#[test]
fn combined_clear_is_atomic_across_color_and_packed_depth_stencil() {
    let mut r = Rig::new();
    r.cpu
        .map(0x5000, vec![0x55; 512], Permissions::READ_WRITE)
        .unwrap();
    r.gpu
        .map(
            GpuVa(3 << 32),
            r.cpu.pin(0x5000, 512, Permissions::READ_WRITE).unwrap(),
        )
        .unwrap();
    let mut m = clear();
    m.pop();
    m.extend([
        (0xfe0, 3),
        (0xfe4, 0),
        (0xfe8, 0x14),
        (0xfec, 0),
        (0xff0, 0),
        (0x1228, 4),
        (0x122c, 4),
        (0x1230, 1),
        (0x1538, 1),
        (0x19bc, 0),
        (0xd90, 1f32.to_bits()),
        (0xda0, 0x42),
        (0x19d0, 0x3f),
    ]);
    let depth = |r: &Rig| r.cpu.read_u32(0x5000).unwrap();
    for invalid in [(0x804, 64), (0xfe0, 2), (0x19d0, 0x43f)] {
        m.insert(m.len() - 1, invalid);
        assert!(r.prepare(&m).is_err());
        assert_eq!(r.pixels(), [0x55; 64]);
        assert_eq!(depth(&r), 0x55555555);
        m.remove(m.len() - 2);
    }
    let work = r.prepare(&m).unwrap();
    assert_eq!(work.stats().clear_launches, 2);
    assert_eq!(r.pixels(), [0x55; 64]);
    assert_eq!(depth(&r), 0x55555555);
    work.commit();
    assert_eq!(r.pixels().as_slice(), [255, 0, 0, 255].repeat(16));
    assert_eq!(depth(&r), 0xffffff42);
}

#[test]
fn trial_sub_gob_depth_preserves_padding_and_ignores_unused_array_stride() {
    let mut r = Rig::new();
    let mut methods = vec![
        (0, MAXWELL_B),
        (0xfe0, 2),
        (0xfe4, 0),
        (0xfe8, 10),
        (0xfec, 0x30),
        (0xff0, 1024),
        (0x1228, 2),
        (0x122c, 2),
        (0x1230, 1),
        (0x1538, 1),
        (0x19bc, 0),
        (0xff4, 2 << 16),
        (0xff8, 2 << 16),
        (0x10f8, 0),
        (0xd90, 1f32.to_bits()),
        (0x19d0, 1),
    ];
    assert!(r.prepare(&methods).is_err());
    experimental_layered(|| {
        let plan = r.prepare(&methods).unwrap();
        assert_eq!(plan.stats().cleared_bytes, 16);
        methods.extend([(0x179c, 1), (0x19d0, 1)]);
        assert!(r.prepare(&methods).is_err());
        assert_eq!(r.pixels(), [0x55; 64]);
        plan.commit();
        let mut expected = [0x55; 64];
        for i in [0, 4, 16, 20] {
            expected[i..i + 4].copy_from_slice(&1f32.to_le_bytes());
        }
        assert_eq!(r.pixels(), expected);
    });
}
