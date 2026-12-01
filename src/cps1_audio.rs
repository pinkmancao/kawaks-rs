use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

use ymfm_sys::{
    ffi::{create_chip_with_callbacks, ChipType},
    ChipPtr, InterfaceCallbacks, InterfaceHandler,
};

pub(crate) const CLOCK: u64 = 3_579_545;
const FM_DIVIDER: u64 = 64;
const OKI_CLOCK: u64 = 1_000_000;

#[derive(Clone, Copy, Default)]
struct FmTimers {
    clock: u64,
    deadline: [Option<u64>; 2],
    busy_until: u64,
    irq: bool,
}

pub(crate) struct Cps1Audio {
    fm: RefCell<ChipPtr>,
    timers: Rc<Cell<FmTimers>>,
    cycle: u64,
    fm_output: [i32; 2],
    oki: Oki,
    pub command: u8,
    pub fade: u8,
}

impl Default for Cps1Audio {
    fn default() -> Self {
        let timers = Rc::new(Cell::new(FmTimers::default()));
        let set = Rc::clone(&timers);
        let advance = Rc::clone(&timers);
        let busy = Rc::clone(&timers);
        let set_busy = Rc::clone(&timers);
        let irq = Rc::clone(&timers);
        let callbacks = InterfaceHandler {
            advance_clock: Some(Box::new(move |cycles| {
                let mut t = advance.get();
                t.clock += cycles as u64;
                let mut expired = 0;
                for (index, deadline) in t.deadline.iter_mut().enumerate() {
                    if deadline.is_some_and(|at| at <= t.clock) {
                        *deadline = None;
                        expired |= 1 << index;
                    }
                }
                advance.set(t);
                expired
            })),
            ymfm_set_timer: Some(Box::new(move |number, duration| {
                let mut t = set.get();
                t.deadline[number as usize] =
                    u64::try_from(duration).ok().map(|cycles| t.clock + cycles);
                set.set(t);
            })),
            ymfm_is_busy: Some(Box::new(move || busy.get().clock < busy.get().busy_until)),
            ymfm_set_busy_end: Some(Box::new(move |cycles| {
                let mut t = set_busy.get();
                t.busy_until = t.clock + u64::from(cycles);
                set_busy.set(t);
            })),
            ymfm_update_irq: Some(Box::new(move |active| {
                let mut t = irq.get();
                t.irq = active;
                irq.set(t);
            })),
            ..InterfaceHandler::default()
        };
        let fm = create_chip_with_callbacks(
            ChipType::Ym2151,
            CLOCK as u32,
            Box::new(InterfaceCallbacks::new(callbacks)),
        );
        Self {
            fm: RefCell::new(fm),
            timers,
            cycle: 0,
            fm_output: [0; 2],
            oki: Oki::default(),
            command: 0,
            fade: 0,
        }
    }
}

impl Clone for Cps1Audio {
    fn clone(&self) -> Self {
        let mut copy = Self::default();
        let state = self.fm.borrow_mut().pin_mut().save_state();
        copy.fm.get_mut().pin_mut().restore_state(&state);
        copy.timers.set(self.timers.get());
        copy.cycle = self.cycle;
        copy.fm_output = self.fm_output;
        copy.oki = self.oki.clone();
        copy.command = self.command;
        copy.fade = self.fade;
        copy
    }
}

impl Cps1Audio {
    pub fn advance(&mut self, cycle: u64, samples: &[u8]) {
        if cycle <= self.cycle {
            return;
        }
        let fm = self.fm.get_mut();
        for _ in self.cycle / FM_DIVIDER..cycle / FM_DIVIDER {
            fm.pin_mut().generate(&mut self.fm_output);
        }
        self.oki.advance(cycle - self.cycle, samples);
        self.cycle = cycle;
    }

    pub fn irq(&self) -> bool {
        self.timers.get().irq
    }

    pub fn read(&self, address: u16) -> u8 {
        match address {
            0xf000..=0xf001 => self.fm.borrow_mut().pin_mut().read(u32::from(address & 1)),
            0xf002 => self.oki.status(),
            0xf008 => self.command,
            0xf00a => self.fade,
            _ => 0xff,
        }
    }

    pub fn write(&mut self, address: u16, value: u8, samples: &[u8]) {
        match address {
            0xf000..=0xf001 => self
                .fm
                .get_mut()
                .pin_mut()
                .write(u32::from(address & 1), value),
            0xf002 => self.oki.write(value, samples),
            0xf006 => self.oki.pin7 = value & 1 != 0,
            _ => {}
        }
    }

    pub fn sample(&self) -> [i16; 2] {
        let fm = self.fm_output[0] + self.fm_output[1];
        let mono = (fm * 35 + self.oki.output * 30) / 100;
        [mono.clamp(i16::MIN.into(), i16::MAX.into()) as i16; 2]
    }

    pub fn hash_state(&self, hash: &mut crc32fast::Hasher) {
        hash.update(&self.fm.borrow_mut().pin_mut().save_state());
        let timers = self.timers.get();
        for cycle in [
            self.cycle,
            timers.clock,
            timers.busy_until,
            timers.deadline[0].unwrap_or(u64::MAX),
            timers.deadline[1].unwrap_or(u64::MAX),
            self.oki.phase,
        ] {
            hash.update(&cycle.to_le_bytes());
        }
        hash.update(&[
            timers.irq.into(),
            self.command,
            self.fade,
            self.oki.pin7.into(),
            self.oki.pending.unwrap_or(0xff),
        ]);
        for s in [self.fm_output[0], self.fm_output[1], self.oki.output] {
            hash.update(&s.to_le_bytes());
        }
        for voice in self.oki.voices {
            hash.update(&[voice.active.into(), voice.step as u8, voice.volume]);
            hash.update(&voice.nibble.to_le_bytes());
            hash.update(&voice.end.to_le_bytes());
            hash.update(&voice.signal.to_le_bytes());
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Voice {
    active: bool,
    nibble: u32,
    end: u32,
    signal: i32,
    step: usize,
    volume: u8,
}

#[derive(Clone)]
struct Oki {
    voices: [Voice; 4],
    pending: Option<u8>,
    pin7: bool,
    phase: u64,
    output: i32,
}

impl Default for Oki {
    fn default() -> Self {
        Self {
            voices: [Voice::default(); 4],
            pending: None,
            pin7: true,
            phase: 0,
            output: 0,
        }
    }
}

impl Oki {
    fn status(&self) -> u8 {
        self.voices
            .iter()
            .enumerate()
            .fold(0xf0, |status, (i, v)| status | (u8::from(v.active) << i))
    }

    fn write(&mut self, value: u8, rom: &[u8]) {
        if let Some(sample) = self.pending.take() {
            let table = usize::from(sample) * 8;
            let pointer = |i: usize| {
                let b = &rom[table + i..table + i + 3];
                u32::from_be_bytes([0, b[0], b[1], b[2]]) & 0x3ffff
            };
            let (start, end) = (pointer(0), pointer(3));
            if start < end && (end as usize) < rom.len() {
                for (index, voice) in self.voices.iter_mut().enumerate() {
                    if !voice.active && value & (0x10 << index) != 0 {
                        *voice = Voice {
                            active: true,
                            nibble: start * 2,
                            end: end * 2 + 1,
                            volume: value & 15,
                            ..Voice::default()
                        };
                    }
                }
            }
        } else if value & 0x80 != 0 {
            self.pending = Some(value & 0x7f);
        } else {
            for (index, voice) in self.voices.iter_mut().enumerate() {
                if value & (8 << index) != 0 {
                    voice.active = false;
                }
            }
        }
    }

    fn advance(&mut self, cycles: u64, rom: &[u8]) {
        let period = CLOCK * if self.pin7 { 132 } else { 165 };
        self.phase += cycles * OKI_CLOCK;
        while self.phase >= period {
            self.phase -= period;
            self.output = self
                .voices
                .iter_mut()
                .filter(|v| v.active)
                .map(|v| v.clock(rom))
                .sum();
        }
    }
}

impl Voice {
    fn clock(&mut self, rom: &[u8]) -> i32 {
        const STEPS: [i32; 49] = [
            16, 17, 19, 21, 23, 25, 28, 31, 34, 37, 41, 45, 50, 55, 60, 66, 73, 80, 88, 97, 107,
            118, 130, 143, 157, 173, 190, 209, 230, 253, 279, 307, 337, 371, 408, 449, 494, 544,
            598, 658, 724, 796, 876, 963, 1060, 1166, 1282, 1411, 1552,
        ];
        const INDEX: [isize; 8] = [-1, -1, -1, -1, 2, 4, 6, 8];
        const VOLUME: [i32; 16] = [32, 22, 16, 11, 8, 6, 4, 3, 2, 0, 0, 0, 0, 0, 0, 0];
        let byte = rom[(self.nibble / 2) as usize];
        let code = if self.nibble & 1 == 0 {
            byte >> 4
        } else {
            byte & 15
        };
        let step = STEPS[self.step];
        let magnitude = step / 8
            + (step / 4) * i32::from(code & 1)
            + (step / 2) * i32::from((code >> 1) & 1)
            + step * i32::from((code >> 2) & 1);
        self.signal =
            (self.signal + if code & 8 == 0 { magnitude } else { -magnitude }).clamp(-2048, 2047);
        self.step = self
            .step
            .saturating_add_signed(INDEX[usize::from(code & 7)])
            .min(48);
        self.active = self.nibble < self.end;
        self.nibble += 1;
        self.signal * VOLUME[usize::from(self.volume)] / 2
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ym_timer_asserts_irq_and_oki_decodes_a_voice() {
        let mut audio = Cps1Audio::default();
        let mut rom = vec![0; 0x40000];
        rom[..6].copy_from_slice(&[0, 4, 0, 0, 4, 1]);
        rom[0x400..0x402].fill(0x77);
        for (register, value) in [(0x10, 0xff), (0x11, 3), (0x14, 5)] {
            audio.write(0xf000, register, &rom);
            audio.write(0xf001, value, &rom);
        }
        assert!(!audio.irq());
        audio.advance(128, &rom);
        assert!(audio.irq());
        assert_eq!(audio.read(0xf001) & 1, 1);

        audio.write(0xf002, 0x80, &rom);
        audio.write(0xf002, 0x10, &rom);
        assert_eq!(audio.read(0xf002) & 15, 1);
        audio.advance(650, &rom);
        assert!(audio.sample()[0] > 0);
        audio.advance(3000, &rom);
        assert_eq!(audio.read(0xf002) & 15, 0);
        assert_eq!(audio.sample(), [0; 2]);
    }
}
