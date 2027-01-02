//! Where the light goes. Now and then, for one submission, this reads what
//! some draws find in their images and leave in them, and keeps how much of
//! it is not black, its mean and its maximum. A pass that turns light into
//! black then shows, on a machine where nobody can look at single passes.
//! It changes nothing and keeps no pixels.
use crate::accel::{read, HostDraw, HostFormat, HostTexture};
use crate::fragment_texture::expand;
use crate::resident::HostImage;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fmt::Write;
use std::time::{Duration, Instant};

/// Enough for a large scene, and little enough for a log.
const LINES: usize = 220;
/// No submission gets slower than by this, apart from its last draw.
const TIME: Duration = Duration::from_secs(8);
/// No line is longer.
const LINE: usize = 1800;
/// Samples of one image, evenly spread.
const SAMPLES: usize = 8192;

#[derive(Default)]
struct Survey {
    every: Option<Duration>,
    /// Only submissions after one with that many draws.
    busy: u64,
    last: Option<Instant>,
    draws: u64,
    active: Option<Active>,
    done: Vec<String>,
}
struct Active {
    start: Instant,
    lines: Vec<String>,
    /// Number of each image in the lines, and what it holds if that is known.
    images: BTreeMap<u64, (usize, Option<Light>)>,
    /// Largest area so far by program and first target.
    seen: BTreeMap<(u32, u64), u64>,
}
thread_local! {
    static SURVEY: RefCell<Survey> = RefCell::default();
}

/// What the samples of an image have in common.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Light {
    samples: u32,
    /// Any of the first three channels is not zero.
    lit: u32,
    /// Any channel is not a number or infinite.
    odd: u32,
    sum: [f64; 4],
    most: f32,
}
impl Light {
    fn of(format: HostFormat, bytes: &[u8]) -> Self {
        let size = format.bytes();
        let step = (bytes.len() / size).div_ceil(SAMPLES).max(1);
        // An odd step does not keep to some columns of an even width.
        let step = if step > 1 { step | 1 } else { 1 };
        let mut light = Self::default();
        bytes
            .chunks_exact(size)
            .step_by(step)
            .for_each(|t| light.add(channels(format, t)));
        light
    }
    fn add(&mut self, c: [f32; 4]) {
        self.samples += 1;
        self.lit += u32::from(c[..3].iter().any(|v| *v != 0.));
        if !c.iter().all(|v| v.is_finite()) {
            self.odd += 1;
            return;
        }
        for (sum, v) in self.sum.iter_mut().zip(c) {
            *sum += f64::from(v);
        }
        self.most = c[..3].iter().fold(self.most, |m, v| m.max(v.abs()));
    }
}
impl std::fmt::Display for Light {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let all = self.samples.max(1);
        let [r, g, b, a] = self.sum.map(|s| s / f64::from((all - self.odd).max(1)));
        write!(f, "lit={}%", (self.lit * 100).div_ceil(all))?;
        write!(f, " mean={r:.3},{g:.3},{b:.3},{a:.3} max={:.3}", self.most)?;
        if self.odd != 0 {
            write!(f, " nonfinite={}", self.odd)?;
        }
        Ok(())
    }
}

/// Channels of one texel. What a format lacks is zero, and alpha one.
fn channels(format: HostFormat, t: &[u8]) -> [f32; 4] {
    let byte = |i: usize| f32::from(t[i]) / 255.;
    let float = |i: usize| f32::from_le_bytes(t[4 * i..4 * i + 4].try_into().expect("4 bytes"));
    let word = || u32::from_le_bytes(t[..4].try_into().expect("4 bytes"));
    let half = |i: usize| {
        let bits = u32::from(u16::from_le_bytes([t[2 * i], t[2 * i + 1]]));
        let value = expand(bits & 0x7fff, 10);
        if bits & 0x8000 == 0 {
            value
        } else {
            -value
        }
    };
    use HostFormat::*;
    match format {
        R8 => [byte(0), 0., 0., 1.],
        Rg8 => [byte(0), byte(1), 0., 1.],
        Rgba8 | Rgba8Srgb => [byte(0), byte(1), byte(2), byte(3)],
        Bgra8 => [byte(2), byte(1), byte(0), byte(3)],
        Rgb10a2 => {
            let part = |at: u32| (word() >> at & 1023) as f32 / 1023.;
            [part(0), part(10), part(20), (word() >> 30) as f32 / 3.]
        }
        Rgb11f => {
            let w = word();
            [
                expand(w & 0x7ff, 6),
                expand(w >> 11 & 0x7ff, 6),
                expand(w >> 22, 5),
                1.,
            ]
        }
        R16f => [half(0), 0., 0., 1.],
        Rg16f => [half(0), half(1), 0., 1.],
        Rgba16f => [half(0), half(1), half(2), half(3)],
        R32f | Depth32f => [float(0), 0., 0., 1.],
        Rg32f => [float(0), float(1), 0., 1.],
        Rgba32f => [float(0), float(1), float(2), float(3)],
        Depth24Stencil8 => [(word() & 0xff_ffff) as f32 / 16_777_215., 0., 0., 1.],
    }
}

/// Survey a submission whenever `every` has passed since the last time and
/// the submission before it had at least `busy` draws. Or never.
pub fn set_survey(every: Option<Duration>, busy: u64) {
    SURVEY.with_borrow_mut(|s| {
        *s = Survey {
            every,
            busy,
            last: Some(Instant::now()),
            ..Default::default()
        }
    });
}
/// Lines of the last complete survey, once.
pub fn take_survey() -> Vec<String> {
    SURVEY.with_borrow_mut(|s| std::mem::take(&mut s.done))
}
/// A submission starts, which ends the one before.
pub(crate) fn submission() {
    SURVEY.with_borrow_mut(|s| {
        if let Some(active) = s.active.take() {
            s.done = active.lines;
            s.done.push(format!(
                "end draws={} ms={}",
                s.draws,
                active.start.elapsed().as_millis()
            ));
            s.last = Some(Instant::now());
        }
        let due = s
            .every
            .is_some_and(|e| s.last.is_none_or(|l| l.elapsed() >= e));
        if due && s.draws >= s.busy {
            s.active = Some(Active {
                start: Instant::now(),
                lines: vec!["begin".into()],
                images: BTreeMap::new(),
                seen: BTreeMap::new(),
            });
        }
        s.draws = 0;
    });
}

fn rows(image: &HostImage, region: [u32; 4]) -> Option<Vec<u8>> {
    let [x0, y0, x1, y1] = region;
    let texels = x1.checked_sub(x0)? as usize * y1.checked_sub(y0)? as usize;
    let mut rows = vec![0; texels * image.format.bytes()];
    read(image, region, &mut rows).ok()?;
    Some(rows)
}
impl Active {
    fn number(&mut self, id: u64) -> usize {
        let next = self.images.len();
        self.images.entry(id).or_insert((next, None)).0
    }
    fn image(&mut self, image: &HostImage) -> String {
        let n = self.number(image.id);
        let known = self.images[&image.id].1;
        let light = known.or_else(|| {
            let [w, h] = image.size;
            rows(image, [0, 0, w, h]).map(|r| Light::of(image.format, &r))
        });
        self.images.insert(image.id, (n, light));
        let [w, h] = image.size;
        let text = light.map_or("unread".into(), |l| l.to_string());
        format!("#{n} {:?} {w}x{h} {text}", image.format)
    }
    fn texture(&mut self, t: &HostTexture) -> String {
        let from = match (t.images.first(), t.texels.first()) {
            (Some(image), _) => self.image(image),
            (None, Some(texels)) => {
                let [w, h] = t.size;
                format!("mem {:?} {w}x{h} {}", t.format, Light::of(t.format, texels))
            }
            (None, None) => "nothing".into(),
        };
        format!("{from} {:?}x{}x{}", t.kind, t.layers, t.levels)
    }
}

/// What a draw is about to change, if it is worth a line.
pub(crate) struct Before {
    program: u32,
    targets: Vec<Option<Vec<u8>>>,
    textures: Vec<String>,
}
/// Called before every draw.
pub(crate) fn before(draw: &HostDraw<'_>) -> Option<Before> {
    let mut active = SURVEY.with_borrow_mut(|s| {
        s.draws += 1;
        s.active.take()
    })?;
    let result = active.before(draw);
    SURVEY.with_borrow_mut(|s| s.active = Some(active));
    result
}
impl Active {
    fn before(&mut self, draw: &HostDraw<'_>) -> Option<Before> {
        let [x0, y0, x1, y1] = draw.region;
        let area = u64::from(x1.saturating_sub(x0)) * u64::from(y1.saturating_sub(y0));
        let all = u64::from(draw.size[0]) * u64::from(draw.size[1]);
        let first = draw.targets.first()?;
        // The passes at the end change whole pictures. Some room is for them.
        let share = if area * 2 < all { 2 } else { 1 };
        if self.lines.len() * share >= LINES
            || self.start.elapsed() * share as u32 > TIME
            || area * 64 < all
        {
            return None;
        }
        let words = draw.program.fragment.iter();
        let program = words.fold(0x811c_9dc5u32, |h, w| (h ^ w).wrapping_mul(0x0100_0193));
        let largest = self.seen.entry((program, first.id)).or_default();
        // The same again is only of interest if it covers much more.
        if area < *largest * 4 || area == 0 {
            return None;
        }
        *largest = area;
        Some(Before {
            program,
            textures: draw.textures.iter().map(|t| self.texture(t)).collect(),
            targets: draw.targets.iter().map(|t| rows(t, draw.region)).collect(),
        })
    }
    fn after(&mut self, draw: &HostDraw<'_>, before: Before, failed: Option<&str>, at: u64) {
        let [x0, y0, x1, y1] = draw.region;
        let mut line = format!("draw {at} p={:08x} at={x0},{y0},{x1},{y1}", before.program);
        // Writing to a string cannot fail.
        let _ = match draw.geometry {
            Some(g) => write!(
                line,
                " triangles={} inputs={}",
                g.indices.len() / 3,
                nonzero(&g)
            ),
            None => write!(line, " corners={}", draw.vertices.len() / 4),
        };
        if let Some(d) = &draw.depth {
            let _ = write!(
                line,
                " depth={}{}",
                d.function,
                if d.write { "w" } else { "" }
            );
        }
        for (i, (target, old)) in draw.targets.iter().zip(before.targets).enumerate() {
            let n = self.number(target.id);
            let _ = write!(line, "; out{i}=#{n} {:?}", target.format);
            let size = target.format.bytes();
            if let (Some(old), Some(new)) = (old, rows(target, draw.region)) {
                let mut light = Light::default();
                let mut count = 0u64;
                for (new, _) in (new.chunks_exact(size).zip(old.chunks_exact(size)))
                    .filter(|(new, old)| new != old)
                {
                    light.add(channels(target.format, new));
                    count += 1;
                }
                let all = (old.len() / size).max(1) as u64;
                let _ = write!(line, " changed={}%", (count * 100).div_ceil(all));
                if count != 0 {
                    let _ = write!(line, " {light}");
                }
                // The same picture again changes nothing, and is not black.
                let _ = write!(line, " region({})", Light::of(target.format, &new));
            }
            if let Some(Some(blend)) = draw.blends.get(i) {
                let _ = write!(line, " blend={:x}", blend.pack());
            }
        }
        for (i, texture) in before.textures.iter().enumerate() {
            let _ = write!(line, "; in{i}={texture}");
        }
        for (i, bank) in draw.banks.iter().enumerate() {
            let words = bank.chunks_exact(4);
            let all = words.len();
            let some = words.filter(|w| w.iter().any(|b| *b != 0)).count();
            let _ = write!(
                line,
                "{}{some}/{all}",
                if i == 0 { "; banks=" } else { "," }
            );
        }
        if let Some(why) = failed {
            let _ = write!(line, "; failed={why}");
        }
        line.truncate(LINE);
        self.lines.push(line);
    }
}
/// For every attribute the share of corners where it is not all zero.
fn nonzero(g: &crate::accel::HostGeometry<'_>) -> String {
    let each = g.attributes.max(1) as usize * 4;
    let vertices = (g.words.len() / each).max(1);
    let share = |a: usize| {
        let of = |v: &[u32]| v[4 * a..4 * a + 3].iter().any(|w| w & 0x7fff_ffff != 0);
        g.words.chunks_exact(each).filter(|v| of(v)).count() * 100 / vertices
    };
    let all: Vec<_> = (0..g.attributes as usize)
        .map(|a| share(a).to_string())
        .collect();
    all.join(",")
}
/// Called after every draw, with what [`before`] returned.
pub(crate) fn after(draw: &HostDraw<'_>, before: Option<Before>, failed: Option<&str>) {
    let Some((mut active, at)) =
        SURVEY.with_borrow_mut(|s| s.active.take().map(|active| (active, s.draws)))
    else {
        return;
    };
    if let Some(before) = before {
        active.after(draw, before, failed, at);
    }
    let storage = draw.storage.iter().flat_map(|s| s.layers);
    let depth = draw.depth.as_ref().map(|d| d.image);
    for image in draw.targets.iter().chain(storage).copied().chain(depth) {
        if let Some(known) = active.images.get_mut(&image.id) {
            known.1 = None;
        }
    }
    SURVEY.with_borrow_mut(|s| s.active = Some(active));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn texels_become_their_channels() {
        let one = 1f32.to_le_bytes();
        let pairs: [(HostFormat, &[u8], [f32; 4]); 8] = [
            (HostFormat::R8, &[255], [1., 0., 0., 1.]),
            (HostFormat::Bgra8, &[0, 0, 255, 0], [1., 0., 0., 0.]),
            (HostFormat::Rgb10a2, &[0xff, 3, 0, 0xc0], [1., 0., 0., 1.]),
            (
                HostFormat::Rgb11f,
                &(15u32 << 6 | 14 << 17).to_le_bytes(),
                [1., 0.5, 0., 1.],
            ),
            (HostFormat::Rg16f, &[0, 0x3c, 0, 0xbc], [1., -1., 0., 1.]),
            (HostFormat::R32f, &one, [1., 0., 0., 1.]),
            (HostFormat::Depth32f, &one, [1., 0., 0., 1.]),
            (
                HostFormat::Depth24Stencil8,
                &[255, 255, 255, 7],
                [1., 0., 0., 1.],
            ),
        ];
        for (format, texel, expected) in pairs {
            assert_eq!(texel.len(), format.bytes());
            assert_eq!(channels(format, texel), expected, "{format:?}");
        }
    }
    #[test]
    fn light_counts_what_is_not_black() {
        let mut texels = vec![0u8; 4 * 100];
        texels[..4].copy_from_slice(&[255, 0, 0, 255]);
        let light = Light::of(HostFormat::Rgba8, &texels);
        assert_eq!((light.samples, light.lit, light.most), (100, 1, 1.));
        assert_eq!(
            light.to_string(),
            "lit=1% mean=0.010,0.000,0.000,0.010 max=1.000"
        );
        let odd = Light::of(HostFormat::R32f, &f32::NAN.to_le_bytes());
        assert!(odd.to_string().ends_with("nonfinite=1"));
        // A large image is not read completely, yet all over.
        let many = Light::of(HostFormat::R8, &vec![1; 1 << 20]);
        assert!((4096..=SAMPLES as u32).contains(&many.samples));
        assert_eq!(many.lit, many.samples);
    }
}
