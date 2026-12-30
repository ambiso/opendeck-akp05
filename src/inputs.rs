use mirajazz::{
    error::MirajazzError,
    state::{DeviceStateReader, DeviceStateUpdate},
    types::DeviceInput,
};

use crate::mappings::{ENCODER_COUNT, KEY_COUNT};

const MAX_TAP_MOVEMENT: u16 = 20;

pub fn process_input(input: u8, state: u8) -> Result<DeviceInput, MirajazzError> {
    log::debug!("Processing input: {input}=0x{input:02x}=0b{input:08b}, {state}");

    match input {
        // A generic touch notification has no segment. The 0x40–0x43 report identifies it.
        0x00 => Ok(DeviceInput::NoData),
        (1..=10) => read_button_press(input, state),
        0xa0 | 0xa1 | 0x50 | 0x51 | 0x90 | 0x91 | 0x70 | 0x71 => read_encoder_value(input),
        0x37 | 0x35 | 0x33 | 0x36 | 0x40 | 0x41 | 0x42 | 0x43 | 0x38 | 0x39 => {
            read_encoder_press(input, state)
        }
        _ => Err(MirajazzError::BadData),
    }
}

/// Return the tap code of the dial below X, or 0 between dials.
/// Ranges are from firmware's touch tables (N4 family, S10, CN003 and SS-552).
fn x_to_dial_code(x: u16) -> u8 {
    match x {
        5..=181 => 0x40,
        204..=380 => 0x41,
        403..=579 => 0x42,
        602..=778 => 0x43,
        _ => 0,
    }
}

/// Some N4 Pro firmware only sends finger positions: `TP`, then the phase
/// (0 = down, 1 = move, 2 = up), a zero and X.
fn process_touch(
    report: &[u8],
    touch_start: &mut Option<u16>,
) -> Result<DeviceInput, MirajazzError> {
    let &[_, _, phase, _, high, low, ..] = report else {
        return Err(MirajazzError::BadData);
    };
    let x = u16::from_be_bytes([high, low]);
    match phase {
        0 => *touch_start = Some(x),
        2 => {
            if let Some(start) = touch_start.take()
                && start.abs_diff(x) <= MAX_TAP_MOVEMENT
            {
                return process_input(x_to_dial_code(start), 0);
            }
        }
        _ => {}
    }
    Ok(DeviceInput::NoData)
}

fn process_report(
    report: &[u8],
    protocol_version: usize,
    supports_key_release: bool,
) -> Result<DeviceInput, MirajazzError> {
    // ACK ARX reports stream touch positions and don't indicate a completed tap.
    if report.starts_with(b"ACK\0ARX\0") || (protocol_version > 0 && !report.starts_with(b"ACK")) {
        return Ok(DeviceInput::NoData);
    }

    let Some([input, state, payload @ ..]) = report.get(9..) else {
        return Err(MirajazzError::BadData);
    };
    let input = match (*input, *state, payload) {
        (0, 0, [high, low, padding @ ..])
            if report.starts_with(b"ACK\0\0OK\0\0") && padding.iter().all(|&byte| byte == 0) =>
        {
            // Some firmware sends the starting X instead of a dial code on release.
            let x = u16::from_be_bytes([*high, *low]);
            log::debug!("Touch release with X coordinate {x}");
            x_to_dial_code(x)
        }
        _ => *input,
    };
    process_input(input, if supports_key_release { *state } else { 1 })
}

pub async fn read_updates(
    reader: &DeviceStateReader,
    touch_start: &mut Option<u16>,
) -> Result<Vec<DeviceStateUpdate>, MirajazzError> {
    use DeviceStateUpdate::*;

    // Mirajazz's input callback receives bytes 9 and 10. Coordinate reports
    // also use bytes 11 and 12, so decode the full report here.
    let report = reader.raw_read_data(512).await?;
    let input = if report.starts_with(b"TP") {
        process_touch(&report, touch_start)?
    } else {
        process_report(
            &report,
            reader.protocol_version,
            reader.supports_both_keypress_states,
        )?
    };
    let mut state = reader.states.lock().await;
    let updates = match input {
        DeviceInput::ButtonStateChange(buttons) => press_updates(
            &mut state.buttons,
            buttons,
            reader.supports_both_keypress_states,
            ButtonDown,
            ButtonUp,
        ),
        DeviceInput::EncoderStateChange(encoders) => press_updates(
            &mut state.encoders,
            encoders,
            reader.supports_both_encoder_states,
            EncoderDown,
            EncoderUp,
        ),
        DeviceInput::EncoderTwist(values) => values
            .into_iter()
            .enumerate()
            .filter(|&(_, ticks)| ticks != 0)
            .map(|(index, ticks)| EncoderTwist(index as u8, ticks))
            .collect(),
        DeviceInput::NoData => Vec::new(),
    };
    Ok(updates)
}

fn press_updates(
    previous: &mut Vec<bool>,
    current: Vec<bool>,
    reports_releases: bool,
    down: fn(u8) -> DeviceStateUpdate,
    up: fn(u8) -> DeviceStateUpdate,
) -> Vec<DeviceStateUpdate> {
    let mut updates = Vec::new();
    for (index, (&pressed, &was_pressed)) in current.iter().zip(previous.iter()).enumerate() {
        let index = index as u8;
        if reports_releases {
            match (pressed, was_pressed) {
                (true, false) => updates.push(down(index)),
                (false, true) => updates.push(up(index)),
                _ => {}
            }
        } else if pressed {
            updates.extend([down(index), up(index)]);
        }
    }
    *previous = current;
    updates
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

fn read_encoder_press(input: u8, _state: u8) -> Result<DeviceInput, MirajazzError> {
    let mut encoder_states = vec![false; ENCODER_COUNT];

    let encoder: usize = match input {
        0x37 | 0x40 => 0, // Left most
        0x35 | 0x41 => 1,
        0x33 | 0x42 => 2,
        0x36 | 0x43 => 3, // Right most
        // Ignore swipe for now because they are unreliabe/detected incorrectly
        // 0x38 => 4,
        // 0x39 => 5,
        _ => return Err(MirajazzError::BadData),
    };

    encoder_states[encoder] = true;
    Ok(DeviceInput::EncoderStateChange(encoder_states))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coordinate_releases_identify_taps_and_ignore_gaps() {
        let mut report = *b"ACK\0\0OK\0\0\0\0\0\x6f";
        for (x, expected) in [(111_u16, 0), (302, 1), (500, 2), (700, 3)] {
            report[11..13].copy_from_slice(&x.to_be_bytes());
            let DeviceInput::EncoderStateChange(pressed) =
                process_report(&report, 3, true).unwrap()
            else {
                panic!("touch at {x} did not produce a click");
            };
            assert_eq!(
                pressed,
                std::array::from_fn::<_, ENCODER_COUNT, _>(|i| i == expected)
            );
        }

        for x in [0_u16, 190, 390, 590, 790] {
            report[11..13].copy_from_slice(&x.to_be_bytes());
            assert!(process_report(&report, 3, true).unwrap().is_empty());
        }
    }

    #[test]
    fn only_complete_touch_reports_can_click() {
        for report in [
            b"ACK\0\0OK\0\0\0\x01\0\x6f\0", // Touch-down with the same X as a tap.
            b"ACK\0ARX\0\0\0\0\x6f\0\x41",  // Position sample with X and Y.
            b"ACK\0\0OK\0\0\0\0\0\x6f\x01", // Unexpected data after X.
        ] {
            assert!(process_report(report, 3, true).unwrap().is_empty());
        }
    }

    #[test]
    fn finger_positions_click_on_taps_only() {
        // Real phases and positions recorded on an N4 Pro.
        for (touch, expected) in [
            (&[(0, 84), (2, 84)][..], Some(0)),
            (&[(0, 313), (2, 313)], Some(1)),
            (&[(0, 490), (2, 490)], Some(2)),
            (&[(0, 743), (2, 743)], Some(3)),
            (&[(0, 218), (1, 439), (2, 520)], None),
            (&[(0, 621), (1, 432), (2, 363)], None),
        ] {
            let mut touch_start = None;
            let mut clicked = None;
            for &(phase, x) in touch {
                let [high, low] = u16::to_be_bytes(x);
                let report = [b'T', b'P', phase, 0, high, low];
                if let DeviceInput::EncoderStateChange(dials) =
                    process_touch(&report, &mut touch_start).unwrap()
                {
                    clicked = dials.iter().position(|&pressed| pressed);
                }
            }
            assert_eq!(clicked, expected);
        }
    }

    #[test]
    fn touch_down_waits_for_the_segment_report() {
        // A Pro can carry coordinates in both the touch-down and segment report.
        let mut report = *b"ACK\0\0OK\0\0\0\x01\0\x6f";
        assert!(process_report(&report, 3, true).unwrap().is_empty());

        for (segment, expected) in [
            (0x40, [true, false, false, false]),
            (0x41, [false, true, false, false]),
            (0x42, [false, false, true, false]),
            (0x43, [false, false, false, true]),
        ] {
            report[9..11].copy_from_slice(&[segment, 0]);
            let DeviceInput::EncoderStateChange(pressed) =
                process_report(&report, 3, true).unwrap()
            else {
                panic!("touch segment 0x{segment:02x} did not produce a click");
            };
            assert_eq!(pressed, expected);
        }
    }
}
