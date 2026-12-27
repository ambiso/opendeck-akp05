use std::sync::LazyLock;

use mirajazz::{device::Device, error::MirajazzError};
use serde::{Deserialize, Serialize};
use tokio::{fs, sync::Mutex};

use crate::{
    DEVICES, config,
    led_config::{LedConfig, LedMode, Rgb},
    managed_device::ManagedDevice,
    mappings::ENCODER_COUNT,
};

const STATE_FILE: &str = "led_state.toml";

#[derive(Clone, Copy, Serialize, Deserialize)]
struct LedState {
    // Raw brightness sent to the device. Keep configured levels exact.
    brightness: u8,
    colors: [Rgb; ENCODER_COUNT],
    // Remember the dial position even when several positions map to one raw level.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    lightness: Option<u8>,
    #[serde(skip)]
    muted: bool,
}

impl LedState {
    fn from_config(config: &LedConfig) -> Self {
        let colors = match &config.mode {
            Some(LedMode::Static { colors }) => colors
                .as_slice()
                .try_into()
                .unwrap_or([[255; 3]; ENCODER_COUNT]),
            None | Some(LedMode::Dynamic(_)) => [[255; 3]; ENCODER_COUNT],
        };
        Self {
            brightness: config.brightness.min(100),
            colors,
            lightness: None,
            muted: false,
        }
    }

    fn lightness(&self) -> u8 {
        if let Some(lightness) = self.lightness {
            return lightness.min(100);
        }
        // With integer device levels, 1% is already above the linear part of CIE L*.
        let luminance = f64::from(self.brightness.min(100)) / 100.0;
        (116.0 * luminance.cbrt() - 16.0).round().max(0.0) as u8
    }

    fn set_lightness(&mut self, lightness: u8) {
        self.lightness = Some(lightness);
        // Inverse CIE L* curve. Reserve the device's zero level for off.
        let level = f64::from(lightness);
        let luminance = if lightness <= 8 {
            level / (24389.0 / 27.0)
        } else {
            ((level + 16.0) / 116.0).powi(3)
        };
        self.brightness = (100.0 * luminance).round() as u8;
        if lightness > 0 {
            self.brightness = self.brightness.max(1);
        }
    }

    fn adjust_lightness(&mut self, delta: i32) {
        self.muted = false;
        self.set_lightness((i32::from(self.lightness()) + delta).clamp(0, 100) as u8);
    }

    fn toggle_mute(&mut self) {
        if self.brightness == 0 {
            self.set_lightness(50);
        } else {
            self.muted = !self.muted;
        }
    }

    async fn apply(&self, device: &Device, include_colors: bool) -> Result<(), MirajazzError> {
        let brightness = if self.muted { 0 } else { self.brightness };
        device.set_led_brightness(brightness).await?;
        if include_colors {
            device.set_led_colors(&self.colors).await?;
        }
        Ok(())
    }
}

static STATE: LazyLock<Mutex<Option<LedState>>> =
    LazyLock::new(|| Mutex::new(config::config_path(STATE_FILE).and_then(config::read_toml)));

async fn persist(state: &LedState) {
    let Some(path) = config::config_path(STATE_FILE) else {
        return;
    };
    let data = match toml::to_string(state) {
        Ok(data) => data,
        Err(err) => {
            log::warn!("Failed to serialize LED state: {err}");
            return;
        }
    };
    let temporary = path.with_extension("toml.tmp");
    let result = async {
        if let Some(directory) = path.parent() {
            fs::create_dir_all(directory).await?;
        }
        fs::write(&temporary, data).await?;
        fs::rename(&temporary, &path).await
    }
    .await;
    if let Err(err) = result {
        log::warn!("Failed to save {}: {err}", path.display());
    }
}

pub async fn apply_to_device(
    device: &ManagedDevice,
    config: &LedConfig,
) -> Result<(), MirajazzError> {
    let live = STATE.lock().await;
    let state = live.or_else(|| config.mode.as_ref().map(|_| LedState::from_config(config)));
    if let Some(state) = state {
        device
            .with_awake_device(async |device| state.apply(device, true).await)
            .await?;
    }
    Ok(())
}

async fn update(color: Option<Rgb>, change: impl FnOnce(&mut LedState)) {
    let mut live = STATE.lock().await;
    let state = live.get_or_insert_with(|| LedState::from_config(&config::load().leds));
    change(state);
    persist(state).await;

    // Keep LED changes in order without locking the device registry across USB writes.
    let devices: Vec<_> = DEVICES
        .read()
        .await
        .iter()
        .map(|(id, device)| (id.clone(), device.clone()))
        .collect();
    for (id, device) in devices {
        if let (Some(leds), Some(color)) = (&device.dynamic, color) {
            leds.set_target(color);
        }
        let include_colors = device.dynamic.is_none();
        if let Err(err) = device
            .with_awake_device(async |device| state.apply(device, include_colors).await)
            .await
        {
            device.handle_error(&id, err);
        }
    }
}

pub async fn gauge() -> (u8, Rgb) {
    let live = *STATE.lock().await;
    let state = live.unwrap_or_else(|| LedState::from_config(&config::load().leds));
    let lightness = if state.muted { 0 } else { state.lightness() };
    (lightness, state.colors[0])
}

pub async fn set_color(color: Rgb) {
    update(Some(color), |state| state.colors.fill(color)).await;
}

pub async fn change_lightness(delta: i32) {
    update(None, |state| state.adjust_lightness(delta)).await;
}

pub async fn toggle_mute() {
    update(None, LedState::toggle_mute).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn brightness_controls_preserve_configured_colors_and_mute_restores_raw_level() {
        let colors = [[12, 0, 0], [0, 34, 0], [0, 0, 56], [78, 78, 78]];
        let mut state = LedState::from_config(&LedConfig {
            mode: Some(LedMode::Static {
                colors: colors.to_vec(),
            }),
            brightness: 60,
        });
        assert_eq!(state.brightness, 60);
        assert_eq!(state.lightness(), 82);
        state.toggle_mute();
        assert!(state.muted);
        state.toggle_mute();
        assert!(!state.muted);
        assert_eq!(state.brightness, 60);

        state.adjust_lightness(-32);
        assert_eq!(state.lightness(), 50);
        assert_eq!(state.brightness, 18);
        assert_eq!(state.colors, colors);
    }

    #[test]
    fn dial_keeps_moving_when_raw_brightness_steps_repeat() {
        let mut state = LedState::from_config(&LedConfig {
            brightness: 0,
            ..LedConfig::default()
        });
        for expected in 1..=10 {
            state.adjust_lightness(1);
            assert_eq!(state.lightness(), expected);
            assert_eq!(state.brightness, 1);
        }
        state.adjust_lightness(-10);
        assert_eq!(state.brightness, 0);
    }
}
