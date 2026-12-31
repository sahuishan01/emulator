//! The stencil test of packed depth attachments. Public NVIDIA clb197 fields.

/// What the tests decided about a covered pixel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    StencilFail,
    DepthFail,
    Pass,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Op {
    Keep,
    Zero,
    Replace,
    IncrementClamped,
    DecrementClamped,
    Invert,
    Increment,
    Decrement,
}
impl Op {
    fn decode(value: u32) -> Option<Self> {
        Some(match value {
            1 | 0x1e00 => Self::Keep,
            2 | 0 => Self::Zero,
            3 | 0x1e01 => Self::Replace,
            4 | 0x1e02 => Self::IncrementClamped,
            5 | 0x1e03 => Self::DecrementClamped,
            6 | 0x150a => Self::Invert,
            7 | 0x8507 => Self::Increment,
            8 | 0x8508 => Self::Decrement,
            _ => return None,
        })
    }
}

/// Raw registers of one side: the operations for a failed stencil test, a
/// failed depth test and a pass, then the comparison, reference value,
/// comparison mask and write mask.
pub(crate) type FaceRegisters = [Option<u32>; 7];

/// The test for triangles seen from one side.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Face {
    ops: [Op; 3],
    function: u32,
    reference: u8,
    compare_mask: u8,
    write_mask: u8,
}
impl Face {
    pub fn decode(registers: FaceRegisters) -> Result<Self, &'static str> {
        const REASON: &str = "stencil-state";
        let [fail, depth_fail, pass, function, reference, compare, write] = registers;
        let op = |v: Option<u32>| v.and_then(Op::decode).ok_or(REASON);
        let byte = |v: Option<u32>| v.and_then(|v| u8::try_from(v).ok()).ok_or(REASON);
        let ops = [op(fail)?, op(depth_fail)?, op(pass)?];
        Ok(Self {
            ops,
            function: match function {
                Some(f @ 0x200..=0x207) => f - 0x200,
                Some(f @ 1..=8) => f - 1,
                _ => return Err(REASON),
            },
            reference: byte(reference)?,
            compare_mask: byte(compare)?,
            // It has no effect if nothing writes.
            write_mask: match ops {
                [Op::Keep, Op::Keep, Op::Keep] => 0,
                _ => byte(write)?,
            },
        })
    }
    pub fn host(&self) -> crate::HostStencil {
        crate::HostStencil {
            // The variants are in this order.
            operations: self.ops.map(|op| op as u32),
            function: self.function,
            reference: self.reference.into(),
            compare_mask: self.compare_mask.into(),
            write_mask: self.write_mask.into(),
        }
    }
    /// Whether every pixel passes and none changes.
    pub fn inert(&self) -> bool {
        self.function == crate::depth::ALWAYS && !self.writes()
    }
    pub fn writes(&self) -> bool {
        self.write_mask != 0 && self.ops.iter().any(|&op| op != Op::Keep)
    }
    pub fn accepts(&self, stored: u8) -> bool {
        let [reference, stored] =
            [self.reference, stored].map(|v| f32::from(v & self.compare_mask));
        crate::depth::passes(self.function, reference, stored)
    }
    fn op(&self, outcome: Outcome) -> Op {
        self.ops[match outcome {
            Outcome::StencilFail => 0,
            Outcome::DepthFail => 1,
            Outcome::Pass => 2,
        }]
    }
    /// Whether a pixel with this outcome can change.
    pub fn changes(&self, outcome: Outcome) -> bool {
        self.write_mask != 0 && self.op(outcome) != Op::Keep
    }
    pub fn apply(&self, outcome: Outcome, stored: u8) -> u8 {
        let value = match self.op(outcome) {
            Op::Keep => stored,
            Op::Zero => 0,
            Op::Replace => self.reference,
            Op::IncrementClamped => stored.saturating_add(1),
            Op::DecrementClamped => stored.saturating_sub(1),
            Op::Invert => !stored,
            Op::Increment => stored.wrapping_add(1),
            Op::Decrement => stored.wrapping_sub(1),
        };
        stored & !self.write_mask | value & self.write_mask
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn face(ops: [u32; 3], rest: [u32; 4]) -> Result<Face, &'static str> {
        let [a, b, c] = ops.map(Some);
        let [d, e, f, g] = rest.map(Some);
        Face::decode([a, b, c, d, e, f, g])
    }
    #[test]
    fn operations_have_two_encodings_and_respect_the_write_mask() {
        for (codes, from, to) in [
            ([1, 0x1e00], [0x00, 0x7e, 0xff], [0x00, 0x7e, 0xff]),
            ([2, 0], [0x00, 0x7e, 0xff], [0, 0, 0]),
            ([3, 0x1e01], [0x00, 0x7e, 0xff], [0x35, 0x35, 0x35]),
            ([4, 0x1e02], [0x00, 0x7e, 0xff], [0x01, 0x7f, 0xff]),
            ([5, 0x1e03], [0x00, 0x7e, 0xff], [0x00, 0x7d, 0xfe]),
            ([6, 0x150a], [0x00, 0x7e, 0xff], [0xff, 0x81, 0x00]),
            ([7, 0x8507], [0x00, 0x7e, 0xff], [0x01, 0x7f, 0x00]),
            ([8, 0x8508], [0x00, 0x7e, 0xff], [0xff, 0x7d, 0xfe]),
        ] {
            for code in codes {
                for (at, outcome) in [Outcome::StencilFail, Outcome::DepthFail, Outcome::Pass]
                    .into_iter()
                    .enumerate()
                {
                    let mut ops = [1; 3];
                    ops[at] = code;
                    let full = face(ops, [8, 0x35, 0xff, 0xff]).unwrap();
                    assert_eq!(from.map(|v| full.apply(outcome, v)), to, "{code:x}");
                    let half = face(ops, [8, 0x35, 0xff, 0x0f]).unwrap();
                    let expected = std::array::from_fn(|i| from[i] & 0xf0 | to[i] & 0x0f);
                    assert_eq!(from.map(|v| half.apply(outcome, v)), expected);
                    let keeps = codes[0] == 1;
                    assert_eq!(full.changes(outcome), !keeps);
                    assert_eq!([full.writes(), full.inert()], [!keeps, keeps]);
                    let none = face(ops, [8, 0x35, 0xff, 0]).unwrap();
                    assert!(none.inert() && !none.changes(outcome));
                }
            }
        }
    }
    #[test]
    fn the_masked_reference_is_on_the_left_of_the_comparison() {
        for (function, expected) in [
            [false, false, false],
            [true, false, false],
            [false, true, false],
            [true, true, false],
            [false, false, true],
            [true, false, true],
            [false, true, true],
            [true, true, true],
        ]
        .into_iter()
        .enumerate()
        {
            for code in [1 + function as u32, 0x200 + function as u32] {
                let face = face([1; 3], [code, 0xf5, 0x0f, 0xff]).unwrap();
                // Below, equal to and above the stored value.
                assert_eq!([0x06, 0xa5, 0xf4].map(|v| face.accepts(v)), expected);
            }
        }
    }
    #[test]
    fn a_device_gets_operations_by_number() {
        for code in 0..8 {
            let host = face([code + 1, 1, 3], [2, 0x35, 0xf0, 0x0f])
                .unwrap()
                .host();
            assert_eq!(
                host,
                crate::HostStencil {
                    operations: [code, 0, 2],
                    function: 1,
                    reference: 0x35,
                    compare_mask: 0xf0,
                    write_mask: 0x0f,
                }
            );
        }
    }
    #[test]
    fn unknown_state_is_refused() {
        let good = [1, 1, 3, 8, 0x35, 0xff, 0xff].map(Some);
        assert!(Face::decode(good).is_ok());
        for at in 0..7 {
            let mut bad = good;
            bad[at] = None;
            assert_eq!(Face::decode(bad), Err("stencil-state"), "{at}");
            bad[at] = Some(0x1234);
            assert_eq!(Face::decode(bad), Err("stencil-state"), "{at}");
        }
        // A mask that nothing uses can be unknown.
        let mut keep = good;
        (keep[2], keep[6]) = (Some(1), None);
        assert!(Face::decode(keep).unwrap().inert());
    }
}
