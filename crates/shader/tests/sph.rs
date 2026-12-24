use emulator_shader::sph::{ColorOutput, Header, Kind};

fn header(word0: u32, omap: u32, extra: u32) -> Vec<u8> {
    let mut words = [0u32; 20];
    words[0] = word0;
    words[18] = omap;
    words[19] = extra;
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

#[test]
fn z_a_style_pixel_header_fields() {
    let h = Header::parse(&header(0x0006_5462, 0xf, 0)).expect("80 bytes");
    assert_eq!(h.kind(), Kind::Pixel);
    assert_eq!(h.version(), 3);
    assert!(h.mrt_enable());
    assert!(!h.kills_pixels());
    assert_eq!(h.sass_version(), 3);
    let out = h.fragment_outputs().expect("pixel");
    assert_eq!(out.colors.len(), 4);
    assert_eq!(
        out.colors[3],
        ColorOutput {
            target: 0,
            component: 3,
            register: 3
        }
    );
}

#[test]
fn sparse_outputs_then_sample_mask_then_depth() {
    // RT0.xy, RT2.w, sample mask, depth.
    let h = Header::parse(&header(2, 0x3 | 0x8 << 8, 0x3)).expect("80 bytes");
    let out = h.fragment_outputs().expect("pixel");
    let regs: Vec<_> = out
        .colors
        .iter()
        .map(|c| (c.target, c.component, c.register))
        .collect();
    assert_eq!(regs, [(0, 0, 0), (0, 1, 1), (2, 3, 7)]);
    assert_eq!(out.sample_mask, Some(8));
    assert_eq!(out.depth, Some(9));
}

#[test]
fn rejects_short_and_non_pixel() {
    assert!(Header::parse(&[0; 79]).is_none());
    let v = Header::parse(&header(1, 0xf, 0)).expect("80 bytes");
    assert_eq!(v.kind(), Kind::Vertex);
    assert!(v.fragment_outputs().is_none());
}

#[test]
fn vertex_candidate_requires_vertex_stage_and_supported_header_version() {
    for (word, valid) in [
        (0x461, true),
        (0x421, false),
        (0x861, false),
        (0x462, false),
    ] {
        assert_eq!(
            Header::parse(&header(word, 0, 0))
                .unwrap()
                .is_vertex_program(),
            valid
        );
    }
}

#[test]
fn vertex_position_mask_ignores_neighboring_varyings_and_pixel_headers() {
    let mut h = Header { words: [0; 20] };
    h.words[0] = 0x461;
    h.words[13] = 0xffff_3fff;
    assert_eq!(h.vertex_position_mask(), Some(3));
    h.words[18] = 0xffff_ffa5;
    assert_eq!(h.vertex_clip_mask(), Some(0xa5));
    h.words[0] = 0x1462;
    assert_eq!(h.vertex_position_mask(), None);
    assert_eq!(h.vertex_clip_mask(), None);
}

#[test]
fn depth_without_mask_still_reserves_the_mask_slot() {
    for (colors, depth) in [(0, 1), (1, 5), (15, 5), (0x8000_0001, 9), (u32::MAX, 33)] {
        let out = Header::parse(&header(2, colors, 2))
            .unwrap()
            .fragment_outputs()
            .unwrap();
        assert_eq!(out.sample_mask, None);
        assert_eq!(out.depth, Some(depth));
    }
}

#[test]
fn depth_rejection_excludes_memory_effects_and_depth_or_mask_exports() {
    let pixel = 2 | (3 << 5) | (5 << 10);
    let eligible = |w, extra| {
        Header::parse(&header(w, 15, extra))
            .unwrap()
            .permits_depth_rejection()
    };
    assert!(eligible(pixel, 0));
    assert!(eligible(pixel | (1 << 15), 0));
    for bit in [0, 5, 10, 16, 26] {
        assert!(!eligible(pixel ^ (1 << bit), 0));
    }
    for extra in 1..4 {
        assert!(!eligible(pixel, extra));
    }
}
