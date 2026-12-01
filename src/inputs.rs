use std::time::Instant;

use mirajazz::{error::MirajazzError, types::DeviceInput};

use crate::mappings::{ENCODER_COUNT, KEY_COUNT};
use crate::strip_touch;

pub fn process_input(input: u8, state: u8) -> Result<DeviceInput, MirajazzError> {
    log::debug!("Processing input: {input}=0x{input:02x}=0b{input:08b}, {state}");

    match input {
        (1..=10) => read_button_press(input, state),
        0xa0 | 0xa1 | 0x50 | 0x51 | 0x90 | 0x91 | 0x70 | 0x71 => read_encoder_value(input),
        // Touch strip: a finger is down. The tap or swipe comes at lift.
        0x00 => {
            strip_touch::touch().frame(Instant::now());
            Ok(DeviceInput::NoData)
        }
        // Touch strip: tap on dial 1-4, sent when the finger lifts.
        0x40..=0x43 => {
            strip_touch::touch().finish();
            read_encoder_press(input, state)
        }
        // Touch strip swipes: not mapped to anything yet.
        0x38 | 0x39 => {
            strip_touch::touch().finish();
            Ok(DeviceInput::NoData)
        }
        0x37 | 0x35 | 0x33 | 0x36 => read_encoder_press(input, state),
        _ => Err(MirajazzError::BadData),
    }
}

fn read_button_states(states: &[u8]) -> Vec<bool> {
    let mut bools = vec![];

    for i in 0..KEY_COUNT {
        bools.push(states[i + 1] != 0);
    }

    bools
}

fn read_button_press(input: u8, state: u8) -> Result<DeviceInput, MirajazzError> {
    let mut button_states = vec![0x01];
    button_states.extend(vec![0u8; KEY_COUNT + 1]);

    if input == 0 {
        return Ok(DeviceInput::ButtonStateChange(read_button_states(
            &button_states,
        )));
    }

    let pressed_index: usize = match input {
        (1..=10) => input as usize,
        // Three buttons without displays
        0x00 => 11,
        0x41 => 12,
        0x42 => 13,
        0x43 => 14,
        0x38 => 15,
        _ => return Err(MirajazzError::BadData),
    };
    if pressed_index >= 11 {
        button_states[pressed_index] = 1;
    } else {
        button_states[pressed_index] = state;
    }

    Ok(DeviceInput::ButtonStateChange(read_button_states(
        &button_states,
    )))
}

fn read_encoder_value(input: u8) -> Result<DeviceInput, MirajazzError> {
    let mut encoder_values = vec![0i8; ENCODER_COUNT];

    let (encoder, value): (usize, i8) = match input {
        // Encoder 1 (left most)
        0xa0 => (0, -1),
        0xa1 => (0, 1),
        // Encoder 2
        0x50 => (1, -1),
        0x51 => (1, 1),
        // Encoder 3
        0x90 => (2, -1),
        0x91 => (2, 1),
        // Encoder 4 (right most)
        0x70 => (3, -1),
        0x71 => (3, 1),
        _ => return Err(MirajazzError::BadData),
    };

    encoder_values[encoder] = value;
    Ok(DeviceInput::EncoderTwist(encoder_values))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pressed(input: u8) -> Vec<bool> {
        match process_input(input, 0).unwrap() {
            DeviceInput::EncoderStateChange(states) => states,
            _ => panic!("0x{input:02x} should press a dial"),
        }
    }

    #[test]
    fn strip_frames_and_swipes_press_nothing() {
        for input in [0x00, 0x38, 0x39] {
            assert!(process_input(input, 1).unwrap().is_empty(), "0x{input:02x}");
        }
        strip_touch::touch().finish();
    }

    #[test]
    fn strip_taps_and_knobs_press_their_own_dial() {
        assert_eq!(pressed(0x40), [true, false, false, false]);
        assert_eq!(pressed(0x42), [false, false, true, false]);
        assert_eq!(pressed(0x37), [true, false, false, false]);
        assert_eq!(pressed(0x36), [false, false, false, true]);
    }
}

fn read_encoder_press(input: u8, _state: u8) -> Result<DeviceInput, MirajazzError> {
    let mut encoder_states = vec![false; ENCODER_COUNT];

    let encoder: usize = match input {
        0x37 | 0x40 => 0, // Left most
        0x35 | 0x41 => 1,
        0x33 | 0x42 => 2,
        0x36 | 0x43 => 3, // Right most
        _ => return Err(MirajazzError::BadData),
    };

    encoder_states[encoder] = true;
    Ok(DeviceInput::EncoderStateChange(encoder_states))
}
