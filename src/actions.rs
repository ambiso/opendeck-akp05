use openaction::{Action, Instance, OpenActionResult, async_trait};
use serde::{Deserialize, Serialize};

use crate::led_control;

#[derive(Serialize, Deserialize, Clone)]
#[serde(default)]
pub struct ColorSettings {
    pub color: String,
}
impl Default for ColorSettings {
    fn default() -> Self {
        Self {
            color: "#ffffff".into(),
        }
    }
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(default)]
pub struct BrightnessSettings {
    pub step: u8,
}
impl Default for BrightnessSettings {
    fn default() -> Self {
        Self { step: 5 }
    }
}

fn parse_hex(s: &str) -> Option<[u8; 3]> {
    let s = s.trim_start_matches('#');
    if s.len() != 6 {
        return None;
    }
    let v = u32::from_str_radix(s, 16).ok()?;
    Some([(v >> 16) as u8, (v >> 8) as u8, v as u8])
}

/// Key: set the knob LED color
pub struct SetLedColor;
#[async_trait]
impl Action for SetLedColor {
    const UUID: &'static str = "com.github.ambiso.opendeck-akp05.ledcolor";
    type Settings = ColorSettings;

    async fn key_down(&self, _i: &Instance, s: &Self::Settings) -> OpenActionResult<()> {
        if let Some(color) = parse_hex(&s.color) {
            led_control::set_color(color).await;
            refresh_gauges().await?;
        }
        Ok(())
    }
}

/// Dial: turn to change the knob LED brightness
pub struct LedBrightness;
#[async_trait]
impl Action for LedBrightness {
    const UUID: &'static str = "com.github.ambiso.opendeck-akp05.ledbrightness";
    type Settings = BrightnessSettings;

    async fn will_appear(&self, instance: &Instance, _s: &Self::Settings) -> OpenActionResult<()> {
        instance.set_feedback(&gauge_feedback().await).await
    }

    async fn dial_rotate(
        &self,
        _instance: &Instance,
        settings: &Self::Settings,
        ticks: i16,
        _pressed: bool,
    ) -> OpenActionResult<()> {
        let delta = i32::from(ticks) * i32::from(settings.step.clamp(1, 25));
        led_control::change_lightness(delta).await;
        refresh_gauges().await
    }

    async fn dial_down(&self, _instance: &Instance, _s: &Self::Settings) -> OpenActionResult<()> {
        led_control::toggle_mute().await;
        refresh_gauges().await
    }
}

#[derive(Serialize)]
struct GaugeFeedback {
    level: String,
    indicator: GaugeBar,
}

#[derive(Serialize)]
struct GaugeBar {
    value: u8,
    bar_fill_c: String,
}

async fn gauge_feedback() -> GaugeFeedback {
    let (level, [red, green, blue]) = led_control::gauge().await;
    GaugeFeedback {
        level: format!("{level}%"),
        indicator: GaugeBar {
            value: level,
            bar_fill_c: format!("#{red:02x}{green:02x}{blue:02x}"),
        },
    }
}

async fn refresh_gauges() -> OpenActionResult<()> {
    let feedback = gauge_feedback().await;
    for instance in openaction::visible_instances(LedBrightness::UUID).await {
        instance.set_feedback(&feedback).await?;
    }
    Ok(())
}
