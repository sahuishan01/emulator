use emulator_gpu::{ChannelProcessor, GpuAddressSpace, GpuVa};
use emulator_memory::{AddressSpace, Permissions};
fn rig(index: usize) -> (AddressSpace, GpuAddressSpace, Vec<u8>) {
    let page = [
        include_bytes!("../../../examples/gpu/draw-rgba-page.bin"),
        include_bytes!("../../../examples/gpu/draw-bgra-page.bin"),
        include_bytes!("../../../examples/gpu/draw-scissor-page.bin"),
    ][index];
    let mut cpu = AddressSpace::default();
    cpu.map(0x1000, page.to_vec(), Permissions::READ_WRITE)
        .unwrap();
    let mut gpu = GpuAddressSpace::new(8192).unwrap();
    gpu.map(
        GpuVa(1 << 32),
        cpu.pin(0x1000, 4096, Permissions::READ_WRITE).unwrap(),
    )
    .unwrap();
    let commands = include_bytes!("../../../examples/gpu/draw-rgba-commands.bin");
    let entry = [0u32, 1 | ((commands.len() as u32 / 4) << 10)]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    (cpu, gpu, entry)
}
#[test]
fn full_guest_commands_headers_shaders_and_geometry_match_every_pixel() {
    for index in 0..3 {
        let (cpu, gpu, entry) = rig(index);
        let (_, work) = ChannelProcessor::default().prepare(&gpu, &entry).unwrap();
        assert_eq!(work.draws().len(), 2);
        assert_eq!(work.color_clears().len(), 1);
        assert_eq!(work.draws()[0].vertex.required_registers(), 4);
        assert_eq!(work.draws()[0].fragment.required_registers(), 9);
        let stats = work.commit().1;
        assert_eq!(stats.draw_launches, 2);
        let mut bytes = [0; 512];
        cpu.read(0x1800, &mut bytes).unwrap();
        for y in 0..8 {
            for x in 0..16 {
                let mut p = if (4..12).contains(&x) && (2..6).contains(&y) && (index != 2 || x < 8)
                {
                    [255, 0, 0, 255]
                } else {
                    [0, 255, 0, 255]
                };
                if index == 1 {
                    p.swap(0, 2);
                }
                assert_eq!(
                    &bytes[(y * 16 + x) * 4..(y * 16 + x) * 4 + 4],
                    &p,
                    "variant{index} pixel{x},{y}"
                );
            }
        }
    }
}
#[test]
fn late_invalid_method_cancels_clear_draw_pixels_and_channel_state() {
    let (mut cpu, gpu, mut entry) = rig(0);
    let count = include_bytes!("../../../examples/gpu/draw-rgba-commands.bin").len() as u32 / 4;
    entry[4..8].copy_from_slice(&(1 | ((count + 2) << 10)).to_le_bytes());
    assert!(ChannelProcessor::default().prepare(&gpu, &entry).is_err());
    let mut bytes = [0; 512];
    cpu.read(0x1800, &mut bytes).unwrap();
    assert_eq!(bytes, [0; 512]);
    // Immutable input snapshots cannot be redirected through CPU unmap/address reuse.
    entry[4..8].copy_from_slice(&(1 | (count << 10)).to_le_bytes());
    let (_, work) = ChannelProcessor::default().prepare(&gpu, &entry).unwrap();
    cpu.unmap(0x1000, 4096).unwrap();
    cpu.map(0x1000, vec![0x55; 4096], Permissions::READ_WRITE)
        .unwrap();
    work.commit();
    cpu.read(0x1800, &mut bytes).unwrap();
    assert_eq!(bytes, [0x55; 512]);
    gpu.read(GpuVa((1 << 32) + 0x800), &mut bytes).unwrap();
    assert_eq!(&bytes[..4], &[0, 255, 0, 255]);
}
#[test]
fn late_sampler_selector_persists_and_blocks_legacy_texture_resolution() {
    let (mut cpu, gpu, mut entry) = rig(0);
    let texture = include_bytes!("../../../examples/gpu/texture-rgba-page.bin");
    let count = include_bytes!("../../../examples/gpu/texture-rgba-commands.bin").len() as u32 / 4;
    let processor = ChannelProcessor::default();
    for (offset, data) in [(0x1234u32, 0u32), (0x1234, 1), (0x2608, 31)] {
        cpu.write(0x1000, texture).unwrap();
        let tail = 0x1000 + u64::from(count) * 4;
        cpu.write(tail, &(0x20010000 | (offset / 4)).to_le_bytes())
            .unwrap();
        cpu.write(tail + 4, &data.to_le_bytes()).unwrap();
        entry[4..].copy_from_slice(&(1 | ((count + 2) << 10)).to_le_bytes());
        // The selector is issued after the last draw. It cannot affect
        // earlier texture fetches, but applies to the next submission.
        let (next, work) = processor.prepare(&gpu, &entry).unwrap();
        work.commit();
        entry[4..].copy_from_slice(&(1 | (count << 10)).to_le_bytes());
        // Rebinding the class resets its registers. Use the page's
        // standalone draw for both branches of this comparison.
        let (baseline, _) = processor.prepare(&gpu, &entry).unwrap();
        let launch = [0x400u32, 1 | (2 << 10)].map(u32::to_le_bytes).concat();
        assert!(baseline.prepare(&gpu, &launch).is_ok());
        assert!(next
            .prepare(&gpu, &launch)
            .err()
            .unwrap()
            .contains("UnsupportedDrawState"));
    }
}

#[test]
fn source_mutation_after_prepare_does_not_change_owned_shader_vertex_plan() {
    let (mut cpu, gpu, entry) = rig(0);
    let (_, work) = ChannelProcessor::default().prepare(&gpu, &entry).unwrap();
    let module = work.draws()[0].vertex_spirv.clone();
    cpu.write(0x1a00, &[0; 256]).unwrap();
    cpu.write(0x1d00, &[0; 96]).unwrap();
    assert_eq!(work.draws()[0].vertex_spirv, module);
    work.commit();
    let mut p = [0; 4];
    cpu.read(0x1800, &mut p).unwrap();
    assert_eq!(p, [0, 255, 0, 255]);
}
#[test]
fn shader_vertex_target_feedback_is_rejected_using_backing_identity() {
    let (mut cpu, mut gpu, entry) = rig(0);
    gpu.map(
        GpuVa(2 << 32),
        cpu.pin(0x1000, 4096, Permissions::READ_WRITE).unwrap(),
    )
    .unwrap();
    // Target aliases shader header via a different GPU mapping.
    cpu.write_u32(0x1000 + 2 * 8 + 4, 0xa00).unwrap();
    cpu.write_u32(0x1000 + 8 + 4, 2).unwrap();
    assert!(ChannelProcessor::default()
        .prepare(&gpu, &entry)
        .unwrap_err()
        .contains("DrawInputFeedback"));
}

#[test]
fn dma_after_draw_observes_rendered_bytes_in_submission_order() {
    let (mut cpu, gpu, mut entry) = rig(0);
    let mut commands = include_bytes!("../../../examples/gpu/draw-rgba-commands.bin").to_vec();
    for (offset, data) in [
        (0, 0xb0b5),
        (0x400, 1),
        (0x404, 0x800),
        (0x408, 1),
        (0x40c, 0x8a0),
        (0x418, 4),
        (0x300, 0x182),
    ] {
        commands.extend(
            [0x20010000u32 | (offset / 4), data]
                .into_iter()
                .flat_map(u32::to_le_bytes),
        );
    }
    cpu.write(0x1000, &commands).unwrap();
    entry[4..8].copy_from_slice(&(1 | ((commands.len() as u32 / 4) << 10)).to_le_bytes());
    let (_, work) = ChannelProcessor::default().prepare(&gpu, &entry).unwrap();
    let stats = work.commit().1;
    assert_eq!(
        (
            stats.clear_launches,
            stats.draw_launches,
            stats.copy_launches
        ),
        (1, 2, 1)
    );
    let mut pixel = [0; 4];
    cpu.read(0x18a0, &mut pixel).unwrap();
    assert_eq!(pixel, [0, 255, 0, 255]);
}

#[test]
fn live_frame_preserves_operation_order_and_serial_pixels_without_committing() {
    for index in 0..3 {
        let (cpu, gpu, entry) = rig(index);
        let (_, work) = ChannelProcessor::default().prepare(&gpu, &entry).unwrap();
        let frame = work.graphics_frame().unwrap();
        let mut untouched = [0; 512];
        cpu.read(0x1800, &mut untouched).unwrap();
        assert_eq!(untouched, [0; 512]);
        let work = work.snapshot_inputs().unwrap();
        let pin = gpu
            .pin(GpuVa((1 << 32) + 0x800), 512, emulator_memory::Access::Read)
            .unwrap();
        let mut projected = [0; 512];
        work.read_after(&pin, &mut projected).unwrap();
        assert_eq!(projected.as_slice(), frame.pixels);
        work.commit();
        let mut actual = [0; 512];
        cpu.read(0x1800, &mut actual).unwrap();
        assert_eq!(frame.pixels, actual);
    }
    let (mut cpu, gpu, mut entry) = rig(0);
    cpu.write_u32(0x1000 + 504, 0x20010000 | (0x19d0 / 4))
        .unwrap();
    cpu.write_u32(0x1000 + 508, 0x3c).unwrap();
    entry[4..8].copy_from_slice(&(1u32 | (128 << 10)).to_le_bytes());
    let (_, work) = ChannelProcessor::default().prepare(&gpu, &entry).unwrap();
    assert!(work.graphics_frame().is_err());
}

#[test]
fn live_frame_rejects_backing_aliases_that_disagree_with_the_raster_oracle() {
    let (cpu, mut gpu, entry) = rig(0);
    let base = 1 << 32;
    let id = gpu
        .pin(GpuVa(base), 4096, emulator_memory::Access::Read)
        .unwrap()
        .mapping_ids()
        .next()
        .unwrap();
    gpu.unmap(id).unwrap();
    gpu.map(
        GpuVa(base),
        cpu.pin(0x1000, 0x800, Permissions::READ_WRITE).unwrap(),
    )
    .unwrap();
    // Eight distinct GPU rows all refer to the same retained physical row.
    for row in 0..8 {
        gpu.map(
            GpuVa(base + 0x800 + row * 64),
            cpu.pin(0x1800, 64, Permissions::READ_WRITE).unwrap(),
        )
        .unwrap();
    }
    gpu.map(
        GpuVa(base + 0xa00),
        cpu.pin(0x1a00, 0x600, Permissions::READ_WRITE).unwrap(),
    )
    .unwrap();
    let (_, work) = ChannelProcessor::default().prepare(&gpu, &entry).unwrap();
    assert!(work
        .graphics_frame()
        .unwrap_err()
        .contains("Raster oracle differs"));
    let mut bytes = [0; 512];
    cpu.read(0x1800, &mut bytes).unwrap();
    assert_eq!(bytes, [0; 512]);
    drop(work);
    cpu.read(0x1800, &mut bytes).unwrap();
    assert_eq!(bytes, [0; 512]);
}

#[test]
fn occlusion_report_counts_passing_fragments_including_overdraw() {
    let (mut cpu, gpu, mut entry) = rig(0);
    let size = include_bytes!("../../../examples/gpu/draw-rgba-commands.bin").len();
    let mut commands = vec![0; size];
    cpu.read(0x1000, &mut commands).unwrap();
    let encode = |offset: u32, value: u32| {
        [0x20010000 | (offset / 4), value]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect::<Vec<_>>()
    };
    let mut stream = commands[..8].to_vec();
    stream.extend(encode(0x1514, 1));
    stream.extend(encode(0x151c, 1));
    stream.extend_from_slice(&commands[8..]);
    for (offset, data) in [
        (0x1b00, 1),
        (0x1b04, 0x700),
        (0x1530, 2), // clearing Z-cull statistics must not reset ZPASS
        (0x1b08, 999),
        (0x1b0c, 0x11000002),
        (0x1b04, 0x710),
        (0x1b0c, (21 << 23) | 2),
        (0x1530, 1),
        (0x1b04, 0x704),
        (0x1b0c, 0x11000002),
    ] {
        stream.extend(encode(offset, data));
    }
    cpu.write(0x1000, &stream).unwrap();
    entry[4..].copy_from_slice(&(1u32 | ((stream.len() as u32 / 4) << 10)).to_le_bytes());
    assert!(ChannelProcessor::default().prepare(&gpu, &entry).is_err());
    let (_, work) = ChannelProcessor::default()
        .prepare_at(&gpu, &entry, None, Some(12345))
        .unwrap();
    assert_eq!(work.stats().draw_launches, 2);
    work.commit();
    assert_eq!(cpu.read_u32(0x1700).unwrap(), 128 + 32);
    assert_eq!(cpu.read_u32(0x1704).unwrap(), 0);
    assert_eq!(cpu.read_u64(0x1710).unwrap(), 160);
    assert_eq!(cpu.read_u64(0x1718).unwrap(), 12345);
}

#[test]
fn packed_subsequent_draw_requires_first_and_preserves_noninstanced_pixels() {
    let (mut cpu, gpu, entry) = rig(0);
    let processor = ChannelProcessor::default();
    let (_, reference) = processor.prepare(&gpu, &entry).unwrap();
    let expected = reference.graphics_frame().unwrap().pixels;
    let mut stream = include_bytes!("../../../examples/gpu/draw-rgba-commands.bin").to_vec();
    let launches = stream
        .chunks_exact(8)
        .enumerate()
        .filter(|(_, chunk)| chunk[..4] == (0x20010000u32 | (0x1214 / 4)).to_le_bytes())
        .map(|(index, _)| index * 8)
        .collect::<Vec<_>>();
    assert_eq!(launches.len(), 2);
    let subsequent = (0x20010000u32 | (0x1218 / 4)).to_le_bytes();
    for &index in launches.iter().rev() {
        stream[index..index + 4].copy_from_slice(&subsequent);
        cpu.write(0x1000, &stream).unwrap();
        let result = processor.prepare(&gpu, &entry);
        if index == launches[1] {
            let (_, work) = result.unwrap();
            assert_eq!(work.draws().len(), 2);
            assert_eq!(work.graphics_frame().unwrap().pixels, expected);
        } else {
            assert!(result.is_err());
        }
    }
}

#[test]
fn explicit_array_triangles_match_packed_draw_pixels() {
    let (mut cpu, gpu, mut entry) = rig(0);
    let processor = ChannelProcessor::default();
    let (_, reference) = processor.prepare(&gpu, &entry).unwrap();
    let mut stream = Vec::new();
    let mut count = 0;
    for chunk in include_bytes!("../../../examples/gpu/draw-rgba-commands.bin").chunks_exact(8) {
        if chunk[..4] == (0x20010000u32 | (0x1214 / 4)).to_le_bytes() {
            count += 1;
            for (method, data) in [(0x1618, 4u32), (0xd74, 0), (0xd78, 6), (0x1614, 0)] {
                stream.extend((0x20010000u32 | (method / 4)).to_le_bytes());
                stream.extend(data.to_le_bytes());
            }
        } else {
            stream.extend_from_slice(chunk);
        }
    }
    assert_eq!(count, 2);
    cpu.write(0x1000, &stream).unwrap();
    entry[4..].copy_from_slice(&(1u32 | ((stream.len() as u32 / 4) << 10)).to_le_bytes());
    let (_, work) = processor.prepare(&gpu, &entry).unwrap();
    assert_eq!(
        work.graphics_frame().unwrap().pixels,
        reference.graphics_frame().unwrap().pixels
    );
}

#[test]
fn tiled_draw_matches_linear_reference_including_scissors_and_padding() {
    for variant in 0..3 {
        let (mut cpu, gpu, entry) = rig(variant);
        let processor = ChannelProcessor::default();
        let (_, linear) = processor.prepare(&gpu, &entry).unwrap();
        let expected = linear.graphics_frame().unwrap().pixels;
        let mut bytes =
            vec![0; include_bytes!("../../../examples/gpu/draw-rgba-commands.bin").len()];
        cpu.read(0x1000, &mut bytes).unwrap();
        for chunk in bytes.chunks_exact_mut(8) {
            for (method, value) in [(0x808, 16u32), (0x814, 16)] {
                if chunk[..4] == (0x20010000u32 | method / 4).to_le_bytes() {
                    chunk[4..].copy_from_slice(&value.to_le_bytes());
                }
            }
        }
        cpu.write(0x1000, &bytes).unwrap();
        let mut before = [0; 1024];
        cpu.read(0x1800, &mut before).unwrap();
        let (_, work) = processor.prepare(&gpu, &entry).unwrap();
        assert!(work.graphics_frame().is_err());
        assert_eq!(work.draws()[0].surface.block_height, Some(2));
        work.commit();
        let mut actual = [0; 1024];
        cpu.read(0x1800, &mut actual).unwrap();
        assert_eq!(actual[512..], before[512..]);
        for y in 0..8 {
            for x in 0..16 {
                let source = (y * 16 + x) * 4;
                let dest = x / 8 * 256 + y / 2 * 64 + (x % 8) / 4 * 32 + y % 2 * 16 + x % 4 * 4;
                assert_eq!(&actual[dest..dest + 4], &expected[source..source + 4]);
            }
        }
    }
}

#[test]
fn inactive_shader_and_coverage_controls_validate_reserved_bits_and_reset() {
    let (mut cpu, gpu, mut entry) = rig(0);
    let processor = ChannelProcessor::default();
    let (_, reference) = processor.prepare(&gpu, &entry).unwrap();
    let expected = reference.graphics_frame().unwrap().pixels;
    let base = include_bytes!("../../../examples/gpu/draw-rgba-commands.bin");
    let controls = [
        (0x1604, 0x1ffe, 3),
        (0x1610, 63, 64),
        (0x1684, 1, 2),
        (0xd64, 15, 9),
        (0x790, 255, 256),
        (0x798, 63, 64),
        (0x2ec, 0, 1),
        (0xdd0, 0, 1),
        (0xfb4, 0, 1),
        (0x1528, 0, 1),
        (0x1534, 0, 1),
        (0x300, 3, 4),
        (0x74c, 255, 256),
        (0xfd8, 1, 2),
        (0xfdc, 1, 2),
        (0x12e4, 1, 2),
        (0x19c0, 1, 2),
        (0x1130, 0x13, 4),
        (0x1140, 16, 1),
        (0x11f8, 0x70, 1),
        (0x12e0, 2, 3),
        (0x16b4, 3, 4),
    ];
    for bad in 0..=controls.len() {
        let mut stream = Vec::new();
        for (index, &(offset, valid, invalid)) in controls.iter().enumerate() {
            for value in [invalid, if bad == index { invalid } else { valid }] {
                stream.extend((0x20010000u32 | offset / 4).to_le_bytes());
                stream.extend(u32::to_le_bytes(value));
            }
        }
        // Keep the initial subchannel bind before any state writes.
        stream.splice(..0, base[..8].iter().copied());
        stream.extend_from_slice(&base[8..]);
        cpu.write(0x1000, &stream).unwrap();
        entry[4..].copy_from_slice(&(1u32 | ((stream.len() as u32 / 4) << 10)).to_le_bytes());
        let result = processor.prepare(&gpu, &entry);
        if bad == controls.len() {
            assert_eq!(result.unwrap().1.graphics_frame().unwrap().pixels, expected);
        } else {
            assert!(result.is_err(), "control {bad}");
        }
    }
}

#[test]
fn inactive_streams_blend_and_target_routes_do_not_change_pixels() {
    let (mut cpu, gpu, mut entry) = rig(0);
    let processor = ChannelProcessor::default();
    let (_, reference) = processor.prepare(&gpu, &entry).unwrap();
    let expected = reference.graphics_frame().unwrap().pixels;
    let base = include_bytes!("../../../examples/gpu/draw-rgba-commands.bin");
    for (extra, ok) in [
        ((0x121c, 0x0abc_de01u32), true),
        ((0x121c, 0x11), false),
        ((0x121c, 2), false),     // repeated live slot
        ((0x121c, 0x82), false),  // second slot enabled
        ((0x121c, 0x102), true),  // second slot explicitly disabled
        ((0x121c, 0x182), false), // second slot undefined
        ((0x121c, 0x109), false),
        ((0x1234, 1), true),
        ((0x1234, 2), false),
        ((0x2608, 31), true),
        ((0x2608, 32), false),
        ((0x300, 1), true),
        ((0x300, 4), false),
        ((0x310, 0x0503), true),
        ((0x310, 0x0502), false),
        ((0x310, 0x0600), false),
        ((0x310, 0x10503), false),
        ((0xd7c, 0), true),
        ((0xd7c, 1), true),
        ((0xd7c, 2), false),
        ((0x193c, 0x1800), true),
        ((0x193c, 0x1c9d), true),
        ((0x193c, 0x1806), false),
        ((0x193c, 0x1820), false),
        ((0x193c, 0x0800), false),
        ((0x193c, 0x0000), true),
        ((0x193c, 0x1000), true),
        ((0x193c, 0x2000), true),
        ((0x193c, 0x2800), true),
        ((0x193c, 0x3000), false),
        ((0x193c, 0x3800), false),
        ((0x164c, 0x1000), true),
        ((0x164c, 0x1001), false),
        ((0xf84, 255), true),
        ((0xf84, 256), false),
        ((0xf88, 0x123400), true),
        ((0x11e0, 0x12345688), true),
        ((0x11e0, 0x88888877), false),
        ((0x11ec, 0x99887766), true),
        ((0x151c, 1), true),
        ((0x151c, 2), false),
        ((0x1530, 2), true),
        ((0x1530, 5), false),
        ((0xa18, 0x6420), true),
        ((0xa18, 0x6421), false),
        ((0xa18, 0xe420), false),
        ((0xbf8, 0x6421), true),
        ((0x1880, 1), false),
        // Alpha to coverage and alpha to one, without anti-aliasing.
        ((0x153c, 1), true),
        ((0x153c, 0x11), true),
        ((0x153c, 2), false),
        ((0x1534, 1), false),
        ((0x1360, 1), false),
        ((0x1438, 1), false),
        ((0x754, 2), false),
        ((0x364, 256), false),
        ((0xdac, 0x1b01), false),
        ((0xdb0, 0x1b00), false),
        ((0x1518, f32::NAN.to_bits()), false),
        ((0x1910, 2), false),
        ((0xfbc, 0xfffe), false),
        ((0xf54, 256), false),
        ((0x1a04, 2), false),
        ((0x191c, 0), false),
        ((0x1920, 0), false),
        ((0x19c4, 1), false),
        ((0x1510, 1), true),
        ((0x1510, 255), true),
        ((0x1510, 256), false),
        ((0x1918, 1), false),
        ((0x1380, 1), false),
    ] {
        let mut stream = Vec::new();
        for chunk in base.chunks_exact(8) {
            if chunk[..4] == (0x20010000u32 | 0x1214 / 4).to_le_bytes() {
                for (o, v) in [
                    (0x840, 1),
                    (0x850, 0xd5),
                    (0x890, 0),
                    (0x1880, 1),
                    (0x1880, 0),
                    (0x18fc, 1),
                    (0x1df0, 0x1010),
                    (0x1ffc, 5),
                    (0x1e04, 0x800a),
                    (0x1ef8, 0),
                    (0x754, 1),
                    (0x210, 0),
                    (0xf40, 0),
                    (0x1438, 0),
                    (0x364, 255),
                    (0x20c, 1),
                    (0xf8c, 1),
                    (0x1520, 1),
                    (0x15e4, 1),
                    (0x165c, 1),
                    (0x1518, 3f32.to_bits()),
                    (0x1910, 0xff1),
                    (0xdac, 0x1b01),
                    (0xdac, 0x1b02),
                    (0xdb0, 0x1b02),
                    (0xdc8, 0),
                    (0x1148, 0),
                    (0x1510, 0),
                    (0x12ec, 0),
                    (0x153c, 0),
                    (0x19c4, 1),
                    (0x19c4, 0),
                    (0xf54, 255),
                    (0x1594, 1),
                    (0xfbc, 0xffff),
                    (0xfc8, 1),
                    (0x191c, 0x901),
                    (0x1920, 0x405),
                    (0x1a04, 0x1111),
                    extra,
                ] {
                    stream.extend((0x20010000u32 | o / 4).to_le_bytes());
                    stream.extend(v.to_le_bytes());
                }
            }
            stream.extend_from_slice(chunk);
        }
        cpu.write(0x1000, &stream).unwrap();
        entry[4..].copy_from_slice(&(1u32 | ((stream.len() as u32 / 4) << 10)).to_le_bytes());
        let result = processor.prepare(&gpu, &entry);
        if ok {
            assert_eq!(result.unwrap().1.graphics_frame().unwrap().pixels, expected);
        } else {
            assert!(result.is_err());
        }
    }
}

#[test]
fn r16_draw_writes_half_floats_without_touching_row_or_tile_padding() {
    for tiled in [false, true] {
        for variant in [0, 2] {
            let (mut cpu, gpu, entry) = rig(variant);
            let mut bytes =
                vec![0; include_bytes!("../../../examples/gpu/draw-rgba-commands.bin").len()];
            cpu.read(0x1000, &mut bytes).unwrap();
            for chunk in bytes.chunks_exact_mut(8) {
                for (method, value) in [
                    (0x810, emulator_gpu::R16_FLOAT),
                    (0x808, if tiled { 16 } else { 64 }),
                    (0x814, if tiled { 16 } else { 0x1000 }),
                ] {
                    if chunk[..4] == (0x20010000u32 | method / 4).to_le_bytes() {
                        chunk[4..].copy_from_slice(&value.to_le_bytes());
                    }
                }
            }
            cpu.write(0x1000, &bytes).unwrap();
            let mut expected = [0u8; 1024];
            cpu.read(0x1800, &mut expected).unwrap();
            let (_, work) = ChannelProcessor::default().prepare(&gpu, &entry).unwrap();
            assert!(work.graphics_frame().is_err());
            let mut before = [0u8; 1024];
            cpu.read(0x1800, &mut before).unwrap();
            assert_eq!(before, expected);
            work.commit();
            for y in 0..8 {
                for x in 0..16 {
                    let red =
                        (4..12).contains(&x) && (2..6).contains(&y) && (variant != 2 || x < 8);
                    let dest = if tiled {
                        y / 2 * 64 + x / 8 * 32 + y % 2 * 16 + x % 8 * 2
                    } else {
                        y * 64 + x * 2
                    };
                    expected[dest..dest + 2].copy_from_slice(if red {
                        &[0, 0x3c]
                    } else {
                        &[0, 0]
                    });
                }
            }
            let mut actual = [0u8; 1024];
            cpu.read(0x1800, &mut actual).unwrap();
            assert!(
                actual == expected,
                "tiled={tiled} variant={variant} mismatch at {:?}",
                actual.iter().zip(expected).position(|(a, b)| *a != b)
            );
        }
    }
}

#[test]
fn fixed_volume_layer_is_independent_of_clear_and_resets_before_draw() {
    for (layer, reset, ok) in [
        (1u32, false, true),
        (2, false, false),
        (0x10000, false, false),
        (0x10000, true, true),
    ] {
        let (mut cpu, gpu, mut entry) = rig(0);
        let mut stream = vec![];
        for chunk in include_bytes!("../../../examples/gpu/draw-rgba-commands.bin").chunks_exact(8)
        {
            let op = u32::from_le_bytes(chunk[..4].try_into().unwrap());
            let method = (op & 0x1fff) * 4;
            if method == 0x19d0 || (method == 0x1214 && reset) {
                stream.extend((0x20010000u32 | 0x15cc / 4).to_le_bytes());
                stream.extend(if method == 0x19d0 { layer } else { 0 }.to_le_bytes());
            }
            stream.extend(op.to_le_bytes());
            let val = match method {
                0x804 => 0x600,
                0x808 => 16,
                0x814 => 0x10100,
                0x818 => 2,
                _ => u32::from_le_bytes(chunk[4..].try_into().unwrap()),
            };
            stream.extend(val.to_le_bytes());
        }
        cpu.write(0x1000, &stream).unwrap();
        entry[4..].copy_from_slice(&(1u32 | ((stream.len() as u32 / 4) << 10)).to_le_bytes());
        let initial = [0xadu8; 1024];
        cpu.write(0x1600, &initial).unwrap();
        let result = ChannelProcessor::default().prepare(&gpu, &entry);
        let mut pixels = [0u8; 1024];
        cpu.read(0x1600, &mut pixels).unwrap();
        assert_eq!(pixels, initial);
        assert_eq!(
            result.is_ok(),
            ok,
            "layer={layer} reset={reset} {:?}",
            result.as_ref().err()
        );
        if let Ok((_, work)) = result {
            assert_eq!(work.color_clears()[0].slice, 0);
            assert_eq!(work.draws()[0].surface.slice, if reset { 0 } else { 1 });
            work.commit();
            cpu.read(0x1600, &mut pixels).unwrap();
            let offset = if reset { 0 } else { 512 };
            let center = offset + 256 + 128 + 16;
            assert_eq!(&pixels[center..center + 4], &[255, 0, 0, 255]);
            if reset {
                assert_eq!(&pixels[512..], &initial[512..]);
            } else {
                assert_ne!(&pixels[400..404], &pixels[center..center + 4]);
            }
        }
    }
}

#[test]
fn per_draw_constants_follow_upload_order_and_rollback() {
    let base = include_bytes!("../../../examples/gpu/draw-rgba-commands.bin");
    let (mut cpu, gpu, mut entry) = rig(0);
    let processor = ChannelProcessor::default();
    // Both fragment programs double R8 to produce green and red respectively.
    let mov = 0x4c98_0780_0007_0008u64 | (3 << 34) | (1 << 20);
    for shader in [0x1b00, 0x1c00] {
        cpu.write(shader + 88, &mov.to_le_bytes()).unwrap();
    }
    let stream = |size: u32, bind: u32, address: u32, late: bool| {
        let mut bytes = Vec::new();
        let mut first = true;
        for chunk in base.chunks_exact(8) {
            if chunk[..4] == (0x20010000u32 | 0x1214 / 4).to_le_bytes() {
                let value = if first { 0.5f32 } else { 0.25 };
                let mut push = |off: u32, data: u32| {
                    bytes.extend((0x20010000 | (off / 4)).to_le_bytes());
                    bytes.extend(data.to_le_bytes());
                };
                if first {
                    push(0x2380, size);
                    push(0x2384, 1);
                    push(0x2388, address);
                    push(bind, 0x31);
                    first = false;
                }
                if size >= 8 && address == 0x500 {
                    push(0x238c, 4);
                    push(0x2390, value.to_bits());
                }
            }
            bytes.extend(chunk);
        }
        if late {
            bytes.extend(0x2001048du32.to_le_bytes());
            bytes.extend(2u32.to_le_bytes());
        }
        bytes
    };
    for (size, bind, addr, late, reason) in [
        (4, 0x2490, 0x500, false, "ConstantBuffer"),
        (8, 0x2410, 0x500, false, "ConstantBuffer"),
        (8, 0x2490, 0x800, false, "DrawInputFeedback"),
        (8, 0x2490, 0x500, true, "UnsupportedDrawState"),
        (8, 0x2490, 0x500, false, ""),
    ] {
        let commands = stream(size, bind, addr, late);
        cpu.write(0x1000, &commands).unwrap();
        entry[4..].copy_from_slice(&(1 | ((commands.len() as u32 / 4) << 10)).to_le_bytes());
        let prepared = processor.prepare(&gpu, &entry);
        let mut word = [0; 4];
        cpu.read(0x1504, &mut word).unwrap();
        assert_eq!(word, [0; 4]);
        let mut pixels = [0; 512];
        cpu.read(0x1800, &mut pixels).unwrap();
        assert_eq!(pixels, [0; 512]);
        if !reason.is_empty() {
            let err = prepared.err().expect("must reject invalid constant use");
            assert!(err.contains(reason), "{err}");
            continue;
        }
        let (_, work) = prepared.unwrap();
        cpu.write(0x1504, &1f32.to_le_bytes()).unwrap();
        assert_eq!(work.draws()[0].surface.color[1], 1f32.to_bits());
        assert_eq!(work.draws()[1].surface.color[0], 0.5f32.to_bits());
        work.commit();
        cpu.read(0x1504, &mut word).unwrap();
        assert_eq!(word, 0.25f32.to_le_bytes());
        cpu.read(0x1800, &mut pixels).unwrap();
        assert_eq!(&pixels[..4], &[0, 255, 0, 255]);
        assert_eq!(&pixels[144..148], &[128, 0, 0, 255]);
    }
}

#[test]
fn trailing_upload_cannot_mutate_an_aliased_shader() {
    let (mut cpu, mut gpu, mut entry) = rig(0);
    gpu.map(
        GpuVa(2 << 32),
        cpu.pin(0x1000, 4096, Permissions::READ_WRITE).unwrap(),
    )
    .unwrap();
    let mut commands = include_bytes!("../../../examples/gpu/draw-rgba-commands.bin").to_vec();
    for (method, value) in [
        (0x2380, 4u32),
        (0x2384, 2),
        (0x2388, 0xb00),
        (0x238c, 0),
        (0x2390, 0),
    ] {
        commands.extend((0x20010000u32 | method / 4).to_le_bytes());
        commands.extend(value.to_le_bytes());
    }
    cpu.write(0x1000, &commands).unwrap();
    entry[4..].copy_from_slice(&(1 | ((commands.len() as u32 / 4) << 10)).to_le_bytes());
    let mut before = [0; 4096];
    cpu.read(0x1000, &mut before).unwrap();
    let err = ChannelProcessor::default()
        .prepare(&gpu, &entry)
        .unwrap_err();
    assert!(err.contains("DrawInputFeedback"));
    let mut after = [0; 4096];
    cpu.read(0x1000, &mut after).unwrap();
    assert_eq!(before, after);
}

#[test]
fn clip_enable_does_not_authorize_unimplemented_vertex_clip_exports() {
    let (mut cpu, gpu, mut entry) = rig(0);
    let mut commands = include_bytes!("../../../examples/gpu/draw-rgba-commands.bin").to_vec();
    commands.splice(
        8..8,
        [0x20010000u32 | (0x1510 / 4), 255]
            .into_iter()
            .flat_map(u32::to_le_bytes),
    );
    cpu.write(0x1000, &commands).unwrap();
    entry[4..].copy_from_slice(&(1 | ((commands.len() as u32 / 4) << 10)).to_le_bytes());
    let processor = ChannelProcessor::default();
    processor.prepare(&gpu, &entry).unwrap();
    cpu.write(0x1a00 + 18 * 4, &1u32.to_le_bytes()).unwrap();
    assert!(processor.prepare(&gpu, &entry).is_err());
}

#[test]
fn fragment_depth_and_reciprocal_w_follow_projected_vertices() {
    for reverse in [false, true] {
        let (mut cpu, gpu, entry) = rig(0);
        // Keep only the first draw. The fixture's second vertex program
        // scales X and would overwrite the middle of the reference image.
        let mut entry = entry;
        let words =
            (include_bytes!("../../../examples/gpu/draw-rgba-commands.bin").len() / 4 - 8) as u32;
        entry[4..].copy_from_slice(&(1 | words << 10).to_le_bytes());
        // Emit FragCoord.zw in RG. Both triangles share a continuous
        // horizontal gradient, independent of winding and the diagonal.
        {
            let base = 0x1b00;
            cpu.write(base + 20, &0xc0000000u32.to_le_bytes()).unwrap();
            for (i, attr) in [0x78u64, 0x7c].into_iter().enumerate() {
                let ipa = 0xe003ff800ff7ff00u64 | (attr << 28) | i as u64;
                cpu.write(base + 88 + 8 * i as u64, &ipa.to_le_bytes())
                    .unwrap();
            }
            cpu.write(base + 104, &0x5c9807800ff70002u64.to_le_bytes())
                .unwrap();
            cpu.write(base + 120, &0x0103f8000007f003u64.to_le_bytes())
                .unwrap();
            cpu.write(base + 128, &0xe30000000007000fu64.to_le_bytes())
                .unwrap();
            cpu.write(base + 136, &0x50b0000000070f00u64.to_le_bytes())
                .unwrap();
        }
        let mut positions = [
            [-1f32, -1., 0., 1.],
            [2., -2., 2., 2.],
            [-1., 1., 0., 1.],
            [-1., 1., 0., 1.],
            [2., -2., 2., 2.],
            [2., 2., 2., 2.],
        ];
        if reverse {
            positions.swap(1, 2);
            positions.swap(4, 5);
        }
        let bytes: Vec<_> = positions
            .into_iter()
            .flatten()
            .flat_map(f32::to_le_bytes)
            .collect();
        cpu.write(0x1d00, &bytes).unwrap();
        let processor = ChannelProcessor::default();
        let (_, work) = processor.prepare(&gpu, &entry).unwrap();
        assert!(work.draws()[0].normalized_position_spirv().is_err());
        work.commit();
        let mut pixels = [0; 512];
        cpu.read(0x1800, &mut pixels).unwrap();
        for y in 0..8 {
            for x in 0..16 {
                let t = (x as f32 + 0.5) / 16.;
                let i = (y * 16 + x) * 4;
                assert_eq!(
                    &pixels[i..i + 4],
                    &[
                        (255. * t).round() as u8,
                        (255. * (1. - 0.5 * t)).round() as u8,
                        0,
                        255
                    ]
                );
            }
        }
        cpu.write(0x1b00 + 20, &0x40000000u32.to_le_bytes())
            .unwrap();
        assert!(processor.prepare(&gpu, &entry).is_err());
        let mut after = [0; 512];
        cpu.read(0x1800, &mut after).unwrap();
        assert_eq!(after, pixels);
    }
}
