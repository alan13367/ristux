//! Keyboards and mice, as `/dev/input/eventN`, which `seat` passes on.

use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

use crate::system::{ask, read_words};

const GET_AXIS: u32 = 0x8018_4540;
const SET_CLOCK: u32 = 0x4004_45a0;

const REPORT: u16 = 0;
const KEY: u16 = 1;
const RELATIVE: u16 = 2;
const ABSOLUTE: u16 = 3;
const DROPPED: u16 = 3;
const FIRST_BUTTON: u16 = 0x100;
const AFTER_BUTTONS: u16 = 0x160;

/// What happened, with the names of buttons and keys as Linux has them.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Input {
    /// In pixels.
    Move(f64, f64),
    /// From 0 to 1 on each axis of the screen.
    Place(f64, f64),
    Button(u16, bool),
    /// In steps, to the right and down.
    Wheel(i32, i32),
    Key(u16, bool),
}

pub struct Device {
    file: OwnedFd,
    /// The lowest and the highest place on both axes, if it has places.
    limits: Option<[(i32, i32); 2]>,
    /// All that is held.
    held: Vec<u16>,
    report: Report,
}

/// What came since the last end of a report.
#[derive(Default)]
struct Report {
    by: (i32, i32),
    wheel: (i32, i32),
    place: [Option<i32>; 2],
    keys: Vec<(u16, bool)>,
    /// Some of it is lost.
    is_broken: bool,
}

impl Device {
    pub fn new(file: OwnedFd) -> Self {
        // Times since the start of the computer.
        let _ = ask(&file, SET_CLOCK, &mut [1]);
        let limits = [0, 1].map(|axis| {
            let mut words = [0; 6];
            let result = ask(&file, GET_AXIS + axis, &mut words);
            let limits = (words[1] as i32, words[2] as i32);
            result
                .ok()
                .filter(|()| limits.0 < limits.1)
                .map(|()| limits)
        });
        Self {
            file,
            limits: match limits {
                [Some(x), Some(y)] => Some([x, y]),
                _ => None,
            },
            held: Vec::new(),
            report: Report::default(),
        }
    }

    /// Everything that happened, with the time in milliseconds. Returns false if the device is
    /// gone.
    pub fn read(&mut self, inputs: &mut Vec<(u32, Input)>) -> bool {
        // An event has three numbers of 8 bytes.
        let mut words = [0; 3 * 64];
        loop {
            match read_words(&self.file, &mut words) {
                Ok(count) => {
                    for event in words[..count].as_chunks::<3>().0 {
                        self.take(event, inputs);
                    }
                    if count < words.len() {
                        return true;
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => return true,
                Err(_) => {
                    self.release(0, inputs);
                    return false;
                }
            }
        }
    }

    /// Lets go of everything, because nobody will tell when that happens.
    fn release(&mut self, time: u32, inputs: &mut Vec<(u32, Input)>) {
        let held = std::mem::take(&mut self.held);
        inputs.extend(held.into_iter().map(|code| (time, press(code, false))));
    }

    fn take(&mut self, event: &[u64; 3], inputs: &mut Vec<(u32, Input)>) {
        let [seconds, micros, rest] = *event;
        let time = seconds.wrapping_mul(1000).wrapping_add(micros / 1000) as u32;
        let (kind, code, value) = (rest as u16, (rest >> 16) as u16, (rest >> 32) as i32);
        let report = &mut self.report;
        match (kind, code) {
            (REPORT, DROPPED) => report.is_broken = true,
            (REPORT, _) => self.finish(time, inputs),
            (RELATIVE, 0) => report.by.0 += value,
            (RELATIVE, 1) => report.by.1 += value,
            (RELATIVE, 6) => report.wheel.0 += value,
            // Away from the user is up.
            (RELATIVE, 8) => report.wheel.1 -= value,
            (ABSOLUTE, 0 | 1) => report.place[usize::from(code)] = Some(value),
            // Programs repeat keys themselves.
            (KEY, _) if value != 2 => report.keys.push((code, value != 0)),
            _ => {}
        }
    }

    fn finish(&mut self, time: u32, inputs: &mut Vec<(u32, Input)>) {
        let report = std::mem::take(&mut self.report);
        if report.is_broken {
            self.release(time, inputs);
            return;
        }
        if report.by != (0, 0) {
            let by = Input::Move(report.by.0.into(), report.by.1.into());
            inputs.push((time, by));
        }
        if report.place != [None; 2]
            && let Some(limits) = self.limits
        {
            // An axis that did not change is not in the report.
            let place = [0, 1].map(|axis| {
                let value = report.place[axis].unwrap_or_else(|| self.axis(axis));
                let (lowest, highest) = limits[axis];
                let range = f64::from(highest) - f64::from(lowest);
                ((f64::from(value) - f64::from(lowest)) / range).clamp(0.0, 1.0)
            });
            inputs.push((time, Input::Place(place[0], place[1])));
        }
        for (code, is_pressed) in report.keys {
            // A key may be held since before the session. Its release means nothing.
            if is_pressed == self.held.contains(&code) {
                continue;
            }
            match is_pressed {
                true => self.held.push(code),
                false => self.held.retain(|held| *held != code),
            }
            inputs.push((time, press(code, is_pressed)));
        }
        if report.wheel != (0, 0) {
            inputs.push((time, Input::Wheel(report.wheel.0, report.wheel.1)));
        }
    }

    fn axis(&self, axis: usize) -> i32 {
        let mut words = [0; 6];
        let _ = ask(&self.file, GET_AXIS + axis as u32, &mut words);
        words[0] as i32
    }
}

fn press(code: u16, is_pressed: bool) -> Input {
    match code {
        FIRST_BUTTON..AFTER_BUTTONS => Input::Button(code, is_pressed),
        _ => Input::Key(code, is_pressed),
    }
}

impl AsFd for Device {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.file.as_fd()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(kind: u16, code: u16, value: i32) -> [u64; 3] {
        let rest = u64::from(kind) | u64::from(code) << 16 | u64::from(value as u32) << 32;
        [2, 5000, rest]
    }

    #[test]
    fn a_report_is_one_step() {
        let mut device = Device::new(std::fs::File::open("/dev/null").unwrap().into());
        let mut inputs = Vec::new();
        for event in [
            event(RELATIVE, 0, 3),
            event(RELATIVE, 1, -4),
            event(RELATIVE, 8, 1),
            event(KEY, 0x110, 1),
            event(REPORT, 0, 0),
            event(KEY, 30, 0),
            event(KEY, 31, 1),
            event(KEY, 31, 2),
            event(REPORT, 0, 0),
        ] {
            device.take(&event, &mut inputs);
        }
        let expected = [
            Input::Move(3.0, -4.0),
            Input::Button(0x110, true),
            Input::Wheel(0, -1),
            Input::Key(31, true),
        ];
        assert_eq!(inputs, expected.map(|input| (2005, input)));
        inputs.clear();
        device.take(&event(REPORT, DROPPED, 0), &mut inputs);
        device.take(&event(REPORT, 0, 0), &mut inputs);
        assert_eq!(inputs.len(), 2);
        assert!(
            inputs
                .iter()
                .all(|(_, input)| matches!(input, Input::Button(_, false) | Input::Key(_, false)))
        );
    }
}
