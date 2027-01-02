//! Where the light goes. Now and then, for one submission, this reads what
//! some draws find in their images and leave in them, and keeps how much of
//! it is not black, its mean and its maximum. A pass that turns light into
//! black then shows, on a machine where nobody can look at single passes.
//! It changes nothing and keeps no pixels.
use crate::accel::{read, HostDraw, HostFormat, HostProgram, HostTexture};
use crate::fragment_texture::expand;
use crate::resident::HostImage;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fmt::Write;
use std::time::{Duration, Instant};

/// Enough for a large scene, and little enough for a log.
const LINES: usize = 220;
/// No submission gets slower than by this, apart from its last draw.
const TIME: Duration = Duration::from_secs(12);
/// Objects only get this part of the time and of the lines. The passes that
/// light them come after them, and say more.
const OBJECT_SHARE: u32 = 3;
/// No line is longer.
const LINE: usize = 1800;
/// Time for comparisons with the reference, besides [`TIME`].
const EXACT: Duration = Duration::from_secs(6);
/// Rows of a full-screen pass that are compared.
const STRIP: u32 = 4;
/// Draws of objects that are compared, and the most triangles of one.
const OBJECTS: u32 = 6;
const TRIANGLES: usize = 4000;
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
    /// Of the last draw if it has a line.
    last: Option<Drawn>,
    /// Spent on comparisons.
    exact: Duration,
    objects: u32,
}
#[derive(Clone, Copy)]
struct Drawn {
    at: u64,
    /// See [`is_object`].
    object: bool,
    changed: bool,
}
/// The reference path runs for a part of a draw.
struct Narrow {
    part: [u32; 4],
    followed: Vec<String>,
}
thread_local! {
    static NARROW: RefCell<Option<Narrow>> = const { RefCell::new(None) };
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
        let mean = [r, g, b, a].map(short).join(",");
        write!(f, " mean={mean} max={}", short(self.most.into()))?;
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
        // Alpha is the stencil.
        Depth24Stencil8 => {
            let z = (word() & 0xff_ffff) as f32 / 16_777_215.;
            [z, 0., 0., byte(3)]
        }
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
                "end draws={} ms={} compared-ms={}",
                s.draws,
                active.start.elapsed().as_millis(),
                active.exact.as_millis()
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
                last: None,
                exact: Duration::ZERO,
                objects: 0,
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
        // The stencils of an image are read as bytes.
        let part = match t.images.first() {
            Some(image) if image.format != t.format => format!(" as {:?}", t.format),
            _ => String::new(),
        };
        format!("{from}{part} {:?}x{}x{}", t.kind, t.layers, t.levels)
    }
}

/// What a draw is about to change, if it is worth a line.
pub(crate) struct Before {
    program: u32,
    targets: Vec<Option<Vec<u8>>>,
    textures: Vec<String>,
    depth: Option<String>,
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
/// Called after every compute launch with what it writes.
pub(crate) fn launched(result: Result<&[(u64, Vec<u8>)], &str>) {
    SURVEY.with_borrow_mut(|s| {
        let at = s.draws;
        let Some(active) = s.active.as_mut().filter(|a| a.lines.len() < LINES) else {
            return;
        };
        let text = match result {
            Ok(writes) => {
                let words = writes.iter().flat_map(|w| w.1.chunks(4));
                let (mut all, mut some) = (0u64, 0u64);
                for word in words {
                    all += 1;
                    some += u64::from(word.iter().any(|b| *b != 0));
                }
                format!("writes={} words={some}/{all}", writes.len())
            }
            Err(why) => format!("failed={why}"),
        };
        let mut line = format!("launch after={at} {text}");
        line.truncate(LINE);
        active.lines.push(line);
    });
}
/// Called for every draw that the device is not even asked for, with why.
pub(crate) fn declined(why: &str) {
    SURVEY.with_borrow_mut(|s| {
        let at = s.draws;
        let Some(active) = s.active.as_mut().filter(|a| a.lines.len() < LINES) else {
            return;
        };
        let mut line = format!("declined after={at} {why}");
        line.truncate(LINE);
        // Each triangle of a draw can have the same reason.
        if active.lines.last() != Some(&line) {
            active.lines.push(line);
        }
    });
}
fn area([x0, y0, x1, y1]: [u32; 4]) -> u64 {
    u64::from(x1.saturating_sub(x0)) * u64::from(y1.saturating_sub(y0))
}
fn number(program: &HostProgram) -> u32 {
    let words = program.fragment.iter();
    words.fold(0x811c_9dc5u32, |h, w| (h ^ w).wrapping_mul(0x0100_0193))
}
impl Active {
    /// Whether a draw gets a line.
    fn worth(&self, key: (u32, u64), region: [u32; 4], size: [u32; 2], object: bool) -> bool {
        let area = area(region);
        let all = u64::from(size[0]) * u64::from(size[1]);
        let share = if object { OBJECT_SHARE } else { 1 };
        let spent = self.start.elapsed().saturating_sub(self.exact);
        self.lines.len() * (share as usize) < LINES
            && spent * share <= TIME
            && area * 64 >= all
            && area != 0
            // The same again is only of interest if it covers much more.
            && self.seen.get(&key).is_none_or(|largest| area >= largest * 4)
    }
    fn before(&mut self, draw: &HostDraw<'_>) -> Option<Before> {
        self.last = None;
        let first = draw.targets.first()?;
        // Most draws are small, and this costs less than their numbers.
        if area(draw.region) * 64 < u64::from(draw.size[0]) * u64::from(draw.size[1]) {
            return None;
        }
        let program = number(draw.program);
        let key = (program, first.id);
        if !self.worth(key, draw.region, draw.size, is_object(draw)) {
            return None;
        }
        self.seen.insert(key, area(draw.region));
        Some(Before {
            program,
            textures: draw.textures.iter().map(|t| self.texture(t)).collect(),
            targets: draw.targets.iter().map(|t| rows(t, draw.region)).collect(),
            depth: draw.depth.as_ref().map(|d| self.image(d.image)),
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
            if let Some(s) = d.stencil {
                let [a, b, c] = s.operations;
                let _ = write!(
                    line,
                    " stencil={} {:x}&{:x} keep={a}{b}{c}/{:x}",
                    s.function, s.reference, s.compare_mask, s.write_mask
                );
            }
        }
        if let Some(depth) = &before.depth {
            let _ = write!(line, " on {depth}");
        }
        let mut changed = false;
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
                changed |= count != 0;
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
        self.last = failed.is_none().then_some(Drawn {
            at,
            object: is_object(draw),
            changed,
        });
    }
}

/// Not a pass over the picture, nor the reach of a lamp: those do not write
/// depths.
fn is_object(draw: &HostDraw<'_>) -> bool {
    draw.geometry.is_some() && draw.depth.as_ref().is_some_and(|d| d.write)
}
/// A light that is too small for three places is not none.
fn short(v: f64) -> String {
    if v != 0. && v.abs() < 0.001 {
        format!("{v:.1e}")
    } else {
        format!("{v:.3}")
    }
}

/// Whether a draw that is about to run may be compared with the reference,
/// which needs its pixels from before.
pub(crate) fn wants(
    program: &HostProgram,
    first: &HostImage,
    region: [u32; 4],
    size: [u32; 2],
    triangles: Option<usize>,
    object: bool,
) -> bool {
    SURVEY.with_borrow(|s| {
        s.active.as_ref().is_some_and(|a| {
            a.exact < EXACT
                && triangles.is_none_or(|n| n <= TRIANGLES)
                && (!object || a.objects < OBJECTS)
                && a.worth((number(program), first.id), region, size, object)
        })
    })
}
/// What to compare of the draw that just ran: some rows of a pass, a little
/// below the middle, or much of an object that changed nothing.
pub(crate) fn part([x0, y0, x1, y1]: [u32; 4]) -> Option<[u32; 4]> {
    let last = SURVEY.with_borrow(|s| s.active.as_ref()?.last)?;
    let height = y1.checked_sub(y0)?;
    if !last.object {
        let top = (y0 + height * 5 / 8) & !1;
        return Some([x0, top.max(y0), x1, (top + STRIP).min(y1)]);
    }
    (!last.changed).then_some([x0, y0 + height / 3, x1, y1 - height / 3])
}
/// Keep what `run` finds out while the reference path only looks at `part`.
pub(crate) fn compare(part: [u32; 4], run: impl FnOnce() -> Result<String, &'static str>) {
    let start = Instant::now();
    NARROW.set(Some(Narrow {
        part,
        followed: vec![],
    }));
    let result = run();
    let followed = NARROW.take().map_or(vec![], |n| n.followed);
    SURVEY.with_borrow_mut(|s| {
        let Some(active) = &mut s.active else {
            return;
        };
        active.exact += start.elapsed();
        let Some(last) = active.last.take() else {
            return;
        };
        active.objects += u32::from(last.object);
        let [x0, y0, x1, y1] = part;
        let found = result.unwrap_or_else(|why| format!("refused={why}"));
        let mut line = format!("exact {} at={x0},{y0},{x1},{y1} {found}", last.at);
        for text in followed {
            line.push_str("; ");
            line.push_str(&text);
        }
        line.truncate(2 * LINE);
        active.lines.push(line);
    });
}
/// The pixels the reference path shades.
pub(crate) fn narrowed(bounds: [u32; 4]) -> [u32; 4] {
    NARROW.with_borrow(|n| match n {
        None => bounds,
        Some(n) => {
            let [l, t, r, b] = n.part;
            let [x0, y0] = [bounds[0].max(l), bounds[1].max(t)];
            [x0, y0, bounds[2].min(r).max(x0), bounds[3].min(b).max(y0)]
        }
    })
}
/// Whether to tell where the colors of some pixels come from.
pub(crate) fn follows() -> bool {
    NARROW.with_borrow(|n| n.as_ref().is_some_and(|n| n.followed.len() < 3))
}
pub(crate) fn followed([x, y]: [u32; 2], why: Result<Vec<String>, String>) {
    let text = match why {
        Ok(all) => all.join(" | "),
        Err(why) => why,
    };
    NARROW.with_borrow_mut(|n| {
        if let Some(n) = n {
            n.followed.push(format!("pixel {x},{y} {text}"));
        }
    });
}
/// The light before a draw, after that of the reference and of the device, and
/// a pixel they do not agree about.
pub(crate) fn sides(format: HostFormat, old: &[u8], expected: &[u8], found: &[u8]) -> String {
    let [a, b, c] = [old, expected, found].map(|rows| Light::of(format, rows));
    let mut text = format!("was({a}) want({b}) got({c})");
    let size = format.bytes();
    let differ: Vec<_> = (expected.chunks_exact(size).zip(found.chunks_exact(size)))
        .filter(|(a, b)| a != b)
        .collect();
    if let Some((a, b)) = differ.get(differ.len() / 2) {
        let [a, b] = [a, b].map(|t| channels(format, t).map(|v| short(v.into())).join(","));
        let _ = write!(text, " e.g. want {a} got {b}");
    }
    text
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
    fn a_comparison_only_looks_at_its_part() {
        let whole = [10, 20, 30, 40];
        assert_eq!(narrowed(whole), whole);
        assert!(!follows());
        compare([0, 24, 20, 28], || {
            assert_eq!(narrowed(whole), [10, 24, 20, 28]);
            // Nothing is left of others.
            let [x0, y0, x1, y1] = narrowed([40, 0, 50, 10]);
            assert!(x0 == x1 && y0 == y1);
            assert!(follows());
            (0..3).for_each(|x| followed([x, 24], Ok(vec![])));
            assert!(!follows());
            Ok(String::new())
        });
        assert_eq!(narrowed(whole), whole);
    }
    #[test]
    fn objects_leave_time_and_lines_for_passes() {
        let active = |spent, lines| Active {
            start: Instant::now().checked_sub(spent).expect("uptime"),
            lines: vec![String::new(); lines],
            images: BTreeMap::new(),
            seen: BTreeMap::new(),
            last: None,
            exact: Duration::ZERO,
            objects: 0,
        };
        // A part of a target that is larger than the picture.
        let (region, size) = ([0, 0, 832, 464], [1920, 1080]);
        let worth = |a: &Active, object| a.worth((1, 1), region, size, object);
        let new = active(Duration::ZERO, 1);
        assert!(worth(&new, true) && worth(&new, false));
        let slow = active(Duration::from_secs(6), 1);
        assert!(!worth(&slow, true) && worth(&slow, false));
        let long = active(Duration::ZERO, LINES / 2);
        assert!(!worth(&long, true) && worth(&long, false));
        let over = active(TIME + Duration::from_secs(1), 1);
        assert!(!worth(&over, false));
    }
    #[test]
    fn launches_and_declined_draws_have_lines() {
        // Without a survey there is nothing to keep.
        launched(Ok(&[]));
        declined("x");
        set_survey(Some(Duration::ZERO), 0);
        submission();
        launched(Ok(&[(0, vec![0, 0, 0, 0, 1, 0, 0, 0]), (64, vec![0; 4])]));
        launched(Err("no-descriptor"));
        declined("stores");
        declined("stores");
        submission();
        let lines = take_survey();
        set_survey(None, 0);
        assert_eq!(
            lines[1..4],
            [
                "launch after=0 writes=2 words=1/3",
                "launch after=0 failed=no-descriptor",
                "declined after=0 stores",
            ]
        );
        assert_eq!(lines.len(), 5, "{lines:?}");
    }
    #[test]
    fn little_light_is_not_none() {
        assert_eq!(
            [0., 0.25, 0.0004, -0.00001].map(short),
            ["0.000", "0.250", "4.0e-4", "-1.0e-5"]
        );
    }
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
                &[255, 255, 255, 51],
                [1., 0., 0., 0.2],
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
