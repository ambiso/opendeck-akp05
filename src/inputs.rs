use mirajazz::{
    error::MirajazzError,
    state::{DeviceStateReader, DeviceStateUpdate},
    types::DeviceInput,
};

use crate::mappings::{ENCODER_COUNT, KEY_COUNT};

pub fn process_input(input: u8, state: u8) -> Result<DeviceInput, MirajazzError> {
    log::debug!("Processing input: {input}=0x{input:02x}=0b{input:08b}, {state}");

    match input {
        // Ignore generic touch notifications (0x00) and swipe events (0x38/0x39).
        0x00 | 0x38 | 0x39 => Ok(DeviceInput::NoData),
        (1..=10) => read_button_press(input, state),
        0xa0 | 0xa1 | 0x50 | 0x51 | 0x90 | 0x91 | 0x70 | 0x71 => read_encoder_value(input),
        0x37 | 0x35 | 0x33 | 0x36 | 0x40 | 0x41 | 0x42 | 0x43 => read_encoder_press(input, state),
        _ => Err(MirajazzError::BadData),
    }
}

#[derive(Debug)]
enum ParsedInput {
    Device(DeviceInput),
    /// Physical knob push/release or touch-strip segment event with hardware press state.
    EncoderPress {
        encoder: usize,
        pressed: bool,
    },
}

fn encoder_index(input: u8) -> Option<usize> {
    match input {
        0x37 | 0x40 => Some(0), // Left most
        0x35 | 0x41 => Some(1),
        0x33 | 0x42 => Some(2),
        0x36 | 0x43 => Some(3), // Right most
        _ => None,
    }
}

fn process_report(
    report: &[u8],
    protocol_version: usize,
    supports_key_release: bool,
) -> Result<ParsedInput, MirajazzError> {
    // ACK ARX reports stream touch positions and don't indicate a completed tap.
    if report.starts_with(b"ACK\0ARX\0") || (protocol_version > 0 && !report.starts_with(b"ACK")) {
        return Ok(ParsedInput::Device(DeviceInput::NoData));
    }

    let Some([input, state, payload @ ..]) = report.get(9..) else {
        return Err(MirajazzError::BadData);
    };
    let input = match (*input, *state, payload) {
        (0, 0, [high, low, padding @ ..])
            if report.starts_with(b"ACK\0\0OK\0\0") && padding.iter().all(|&byte| byte == 0) =>
        {
            // N4-family, S10, CN003 and SS-552 firmware can send the starting X
            // instead of a dial code on release. The X ranges come from their
            // touch tables and match across these firmware families.
            let x = u16::from_be_bytes([*high, *low]);
            log::debug!("Touch release with X coordinate {x}");
            [5..=181, 204..=380, 403..=579, 602..=778]
                .iter()
                .position(|range| range.contains(&x))
                .map_or(0, |dial| 0x40 + dial as u8)
        }
        _ => *input,
    };
    if let Some(encoder) = encoder_index(input) {
        log::debug!("Processing encoder input: {input}=0x{input:02x}, {state}");
        return Ok(ParsedInput::EncoderPress {
            encoder,
            pressed: supports_key_release && *state != 0,
        });
    }
    process_input(input, if supports_key_release { *state } else { 1 }).map(ParsedInput::Device)
}

pub async fn read_updates(
    reader: &DeviceStateReader,
) -> Result<Vec<DeviceStateUpdate>, MirajazzError> {
    // Mirajazz's input callback receives bytes 9 and 10. Coordinate reports
    // also use bytes 11 and 12, so decode the full report here.
    let report = reader.raw_read_data(512).await?;
    let input = process_report(
        &report,
        reader.protocol_version,
        reader.supports_both_keypress_states,
    )?;
    let mut state_guard = reader.states.lock().await;
    let state = &mut *state_guard;
    Ok(apply_parsed_input(
        &mut state.buttons,
        &mut state.encoders,
        reader.supports_both_keypress_states,
        reader.supports_both_encoder_states,
        input,
    ))
}

fn apply_parsed_input(
    buttons_state: &mut Vec<bool>,
    encoders_state: &mut Vec<bool>,
    supports_both_keypress_states: bool,
    supports_both_encoder_states: bool,
    input: ParsedInput,
) -> Vec<DeviceStateUpdate> {
    use DeviceStateUpdate::*;

    match input {
        ParsedInput::EncoderPress { encoder, pressed } => {
            apply_encoder_press(encoders_state, encoder, pressed)
        }
        ParsedInput::Device(DeviceInput::ButtonStateChange(buttons)) => press_updates(
            buttons_state,
            buttons,
            supports_both_keypress_states,
            ButtonDown,
            ButtonUp,
        ),
        ParsedInput::Device(DeviceInput::EncoderStateChange(encoders)) => press_updates(
            encoders_state,
            encoders,
            supports_both_encoder_states,
            EncoderDown,
            EncoderUp,
        ),
        ParsedInput::Device(DeviceInput::EncoderTwist(values)) => values
            .into_iter()
            .enumerate()
            .filter(|&(_, ticks)| ticks != 0)
            .map(|(index, ticks)| EncoderTwist(index as u8, ticks))
            .collect(),
        ParsedInput::Device(DeviceInput::NoData) => Vec::new(),
    }
}

fn apply_encoder_press(
    previous: &mut [bool],
    encoder: usize,
    pressed: bool,
) -> Vec<DeviceStateUpdate> {
    let Some(was_pressed) = previous.get_mut(encoder) else {
        return Vec::new();
    };
    let index = encoder as u8;
    match (pressed, *was_pressed) {
        (true, false) => {
            *was_pressed = true;
            vec![DeviceStateUpdate::EncoderDown(index)]
        }
        (true, true) => Vec::new(),
        (false, true) => {
            *was_pressed = false;
            vec![DeviceStateUpdate::EncoderUp(index)]
        }
        // Release-only report (e.g. N4 Pro touch-strip taps or legacy knob firmware).
        (false, false) => vec![
            DeviceStateUpdate::EncoderDown(index),
            DeviceStateUpdate::EncoderUp(index),
        ],
    }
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

    fn apply(
        buttons: &mut Vec<bool>,
        encoders: &mut Vec<bool>,
        report: &[u8],
    ) -> Vec<DeviceStateUpdate> {
        let parsed = process_report(report, 3, true).unwrap();
        apply_parsed_input(buttons, encoders, true, false, parsed)
    }

    #[test]
    fn coordinate_releases_identify_taps_and_ignore_gaps() {
        let mut buttons = vec![false; KEY_COUNT];
        let mut encoders = vec![false; ENCODER_COUNT];
        let mut report = *b"ACK\0\0OK\0\0\0\0\0\x6f";
        for (x, expected) in [(111_u16, 0u8), (302, 1), (500, 2), (700, 3)] {
            report[11..13].copy_from_slice(&x.to_be_bytes());
            let updates = apply(&mut buttons, &mut encoders, &report);
            assert!(
                matches!(
                    updates.as_slice(),
                    [
                        DeviceStateUpdate::EncoderDown(down),
                        DeviceStateUpdate::EncoderUp(up),
                    ] if *down == expected && *up == expected
                ),
                "touch at {x} produced {updates:?} instead of a single click on {expected}"
            );
        }

        for x in [0_u16, 190, 390, 590, 790] {
            report[11..13].copy_from_slice(&x.to_be_bytes());
            assert!(matches!(
                process_report(&report, 3, true).unwrap(),
                ParsedInput::Device(DeviceInput::NoData)
            ));
        }
    }

    #[test]
    fn only_complete_touch_reports_can_click() {
        for report in [
            b"ACK\0\0OK\0\0\0\x01\0\x6f\0", // Touch-down with the same X as a tap.
            b"ACK\0ARX\0\0\0\0\x6f\0\x41",  // Position sample with X and Y.
            b"ACK\0\0OK\0\0\0\0\0\x6f\x01", // Unexpected data after X.
        ] {
            assert!(matches!(
                process_report(report, 3, true).unwrap(),
                ParsedInput::Device(DeviceInput::NoData)
            ));
        }
    }

    #[test]
    fn touch_down_waits_for_the_segment_report() {
        let mut buttons = vec![false; KEY_COUNT];
        let mut encoders = vec![false; ENCODER_COUNT];
        // A Pro can carry coordinates in both the touch-down and segment report.
        let mut report = *b"ACK\0\0OK\0\0\0\x01\0\x6f";
        assert!(apply(&mut buttons, &mut encoders, &report).is_empty());

        for (segment, expected) in [(0x40, 0u8), (0x41, 1), (0x42, 2), (0x43, 3)] {
            report[9..11].copy_from_slice(&[segment, 0]);
            let updates = apply(&mut buttons, &mut encoders, &report);
            assert!(
                matches!(
                    updates.as_slice(),
                    [
                        DeviceStateUpdate::EncoderDown(down),
                        DeviceStateUpdate::EncoderUp(up),
                    ] if *down == expected && *up == expected
                ),
                "touch segment 0x{segment:02x} produced {updates:?} instead of a single click on {expected}"
            );
        }
    }

    #[test]
    fn knob_press_and_release_do_not_double_trigger() {
        let mut buttons = vec![false; KEY_COUNT];
        let mut encoders = vec![false; ENCODER_COUNT];
        let mut report = *b"ACK\0\0OK\0\0\0\0\0\0";

        for (code, expected) in [(0x37, 0u8), (0x35, 1), (0x33, 2), (0x36, 3)] {
            report[9..11].copy_from_slice(&[code, 1]);
            let down = apply(&mut buttons, &mut encoders, &report);
            assert!(
                matches!(down.as_slice(), [DeviceStateUpdate::EncoderDown(dial)] if *dial == expected),
                "knob press 0x{code:02x} produced {down:?}"
            );
            report[9..11].copy_from_slice(&[code, 0]);
            let up = apply(&mut buttons, &mut encoders, &report);
            assert!(
                matches!(up.as_slice(), [DeviceStateUpdate::EncoderUp(dial)] if *dial == expected),
                "knob release 0x{code:02x} produced {up:?}"
            );
        }
    }

    #[test]
    fn touch_swipes_are_ignored_without_error() {
        for swipe in [0x38_u8, 0x39] {
            let report = [b'A', b'C', b'K', 0, 0, b'O', b'K', 0, 0, swipe, 0, 0, 0];
            assert!(matches!(
                process_report(&report, 3, true).unwrap(),
                ParsedInput::Device(DeviceInput::NoData)
            ));
        }
    }
}
