//! A stand-in for a graphics device that draws nothing. With it, a machine
//! without one gets as far in a program as a phone does and can measure all
//! work around the pixels. Every picture is blank, so it says nothing about
//! how anything looks. Only in builds with the feature `no-pixels`.
use emulator_gpu::{Accelerator, HostDraw, HostImage};

#[derive(Default)]
pub struct NoPixels;

type Done = Result<(), &'static str>;
impl Accelerator for NoPixels {
    fn upload(&mut self, _: &HostImage, _: [u32; 4], _: &[u8]) -> Done {
        emulator_gpu::retired_images();
        Ok(())
    }
    fn fill(&mut self, _: &HostImage, _: [u32; 4], _: &[u8], _: u32) -> Done {
        Ok(())
    }
    fn copy(&mut self, _: &HostImage, _: &HostImage, _: [u32; 4]) -> Done {
        Ok(())
    }
    fn draw(&mut self, _: &HostDraw<'_>) -> Done {
        Ok(())
    }
    fn passed(&mut self) -> Result<u64, &'static str> {
        // Everything is visible, so the program leaves nothing out.
        Ok(1 << 16)
    }
    fn forget_passed(&mut self) -> Done {
        Ok(())
    }
    fn marks(&mut self, words: &mut [u32; 256]) -> Done {
        words.fill(0);
        Ok(())
    }
    fn read(&mut self, _: &HostImage, _: [u32; 4], rows: &mut [u8]) -> Done {
        rows.fill(0);
        Ok(())
    }
    fn compares(&self) -> bool {
        false
    }
}

/// Presses A now and then and answers every keyboard, as somebody would who
/// only wants to get on. With the feature `probe-scene` it also tries the
/// other ways to get on and says when the scene changes.
#[derive(Default)]
pub struct Presser {
    down: bool,
    scene: Scene,
}
/// What the last pictures had in common, and how long that has lasted.
#[derive(Default)]
struct Scene {
    window: (u64, u64),
    draws: u64,
    since: u64,
    tried: usize,
    asked: u64,
}
impl Scene {
    const WINDOW: u64 = 20;
    /// Directions are worth trying once A alone did not change anything.
    const PATIENCE: u64 = 80;
    fn look(&mut self, pictures: u64, draws: u64) {
        let (at, before) = self.window;
        if pictures < at + Self::WINDOW {
            return;
        }
        let each = (draws - before) / (pictures - at);
        self.window = (pictures, draws);
        if each.abs_diff(self.draws) * 50 > self.draws {
            println!("display scene picture={pictures} draws_per_picture={each}");
            (self.draws, self.since) = (each, pictures);
        }
    }
    fn input(&mut self, pictures: u64) -> emulator_services::input::HostInput {
        const A: u32 = 1;
        const X: u32 = 1 << 2;
        const PLUS: u32 = 1 << 10;
        let [left, up, right, down] = [1 << 12, 1 << 13, 1 << 14, 1 << 15];
        /// Places on the screen, from here on.
        const TOUCH: u32 = 1 << 16;
        const PLACES: [(u16, u16); 6] = [
            (32768, 32768),
            (32768, 52000),
            (52000, 40000),
            (52000, 60000),
            (14000, 40000),
            (60000, 62000),
        ];
        let ways = [
            A,
            PLUS,
            A,
            X,
            A,
            down,
            A,
            PLUS,
            TOUCH,
            A,
            TOUCH + 1,
            right,
            A,
            TOUCH + 2,
            up,
            A,
            TOUCH + 3,
            left,
            A,
            TOUCH + 4,
            down,
            down,
            A,
            TOUCH + 5,
        ];
        let mut input = emulator_services::input::HostInput::default();
        if pictures < self.since + Self::PATIENCE {
            input.buttons = A;
            return input;
        }
        let way = ways[self.tried % ways.len()];
        self.tried += 1;
        match way.checked_sub(TOUCH) {
            Some(place) => input.touch = Some(PLACES[place as usize]),
            None => input.buttons = way,
        }
        println!("display input picture={pictures} buttons={way:#x}");
        input
    }
}
impl Presser {
    const EVERY: u64 = 20;
    const HELD: u64 = 5;
    pub fn step(&mut self, session: &mut emulator_session::Session, pictures: u64, draws: u64) {
        let probe = cfg!(feature = "probe-scene");
        if probe {
            self.scene.look(pictures, draws);
        }
        let down = pictures % Self::EVERY >= Self::EVERY - Self::HELD;
        if down != self.down {
            self.down = down;
            let input = match (down, probe) {
                (true, true) => self.scene.input(pictures),
                _ => emulator_services::input::HostInput {
                    buttons: down.into(),
                    ..Default::default()
                },
            };
            session.set_input(input).expect("these are buttons");
        }
        if let Some(question) = session.keyboard_request() {
            let most = question.config.max_length.clamp(1, 6) as usize;
            let text = &"Tester"[..most];
            let answer = session.answer_keyboard(question.id, Some(text));
            if probe && self.scene.asked < 40 {
                self.scene.asked += 1;
                println!(
                    "display keyboard picture={pictures} id={} most={} check={} confirm={} \
                     answered={}",
                    question.id,
                    question.config.max_length,
                    question.config.text_check,
                    question.confirm,
                    answer.is_ok()
                );
            }
            if answer.is_err() {
                let _ = session.answer_keyboard(question.id, None);
            }
        }
    }
}
