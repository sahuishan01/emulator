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
/// only wants to get on.
#[derive(Default)]
pub struct Presser {
    down: bool,
}
impl Presser {
    const EVERY: u64 = 20;
    const HELD: u64 = 5;
    pub fn step(&mut self, session: &mut emulator_session::Session, pictures: u64) {
        let down = pictures % Self::EVERY >= Self::EVERY - Self::HELD;
        if down != self.down {
            self.down = down;
            let input = emulator_services::input::HostInput {
                buttons: down.into(),
                ..Default::default()
            };
            session.set_input(input).expect("A is a button");
        }
        if let Some(question) = session.keyboard_request() {
            let most = question.config.max_length.clamp(1, 6) as usize;
            let text = &"Tester"[..most];
            if session.answer_keyboard(question.id, Some(text)).is_err() {
                let _ = session.answer_keyboard(question.id, None);
            }
        }
    }
}
