use crate::{
    led_config::{DynamicConfig, Rgb, Sampling},
    managed_device::ManagedDevice,
    mappings::ENCODER_COUNT,
};
use image::{DynamicImage, GenericImageView};
use tokio::{
    sync::watch,
    time::{Duration, Instant, sleep},
};

pub struct DynamicLeds {
    config: DynamicConfig,
    target: watch::Sender<Option<Rgb>>,
}

impl DynamicLeds {
    pub fn new(config: DynamicConfig) -> Self {
        Self {
            config,
            target: watch::Sender::new(None),
        }
    }

    pub fn observe(&self, key: u8, image: &DynamicImage) {
        if key == self.config.source_key
            && let Some(color) = extract(image, self.config)
        {
            self.set_target(color);
        }
    }

    pub fn set_target(&self, color: Rgb) {
        self.target.send_if_modified(|old| {
            if *old == Some(color) {
                return false;
            }
            *old = Some(color);
            true
        });
    }

    pub fn refresh(&self) {
        self.target.send_modify(|_| {});
    }

    // One writer per connection. Coalesce image updates and never hold the USB
    // lock during a fade delay. Idle devices wait for the next image.
    pub async fn run(&self, device: &ManagedDevice, id: &str) {
        let mut rx = self.target.subscribe();
        rx.mark_changed();
        let duration = Duration::from_millis(self.config.transition_ms.into());
        let mut current = None;
        while rx.changed().await.is_ok() {
            let Some(target) = *rx.borrow_and_update() else {
                continue;
            };
            // The same target is only republished on wake.
            if current == Some(target) {
                current = None;
            }
            let start = current.unwrap_or(target);
            let began = Instant::now();
            log::debug!("Device {id} LED target {target:?}");
            while current != Some(target) {
                if start != target && !duration.is_zero() {
                    sleep(Duration::from_millis(50).min(duration.saturating_sub(began.elapsed())))
                        .await;
                }
                let elapsed = began.elapsed();
                let next = if start == target || elapsed >= duration {
                    target
                } else {
                    blend(
                        start,
                        target,
                        elapsed.as_secs_f32() / duration.as_secs_f32(),
                    )
                };
                if current != Some(next) {
                    if let Err(err) = device
                        .with_awake_device(async |d| {
                            d.set_led_colors(&[next; ENCODER_COUNT]).await?;
                            if current.is_none() {
                                log::info!("Device {id} dynamic LED color {next:?}");
                            }
                            Ok(())
                        })
                        .await
                    {
                        device.handle_error(id, err);
                        break;
                    }
                    current = Some(next);
                }
                if rx.has_changed().unwrap_or(true) {
                    break;
                }
            }
        }
    }
}

fn blend(from: Rgb, to: Rgb, fraction: f32) -> Rgb {
    std::array::from_fn(|i| {
        let a = f32::from(from[i]);
        (a + (f32::from(to[i]) - a) * fraction).round() as u8
    })
}

#[derive(Clone, Copy, Default)]
struct Bucket {
    count: u32,
    sum: [u32; 3],
}

impl Bucket {
    fn add(&mut self, pixel: [u8; 4]) {
        self.count += 1;
        for (sum, value) in self.sum.iter_mut().zip(pixel) {
            *sum += u32::from(value);
        }
    }

    fn color(self) -> Option<Rgb> {
        let peak = *self.sum.iter().max()?;
        // Ignore black backgrounds and JPEG noise. Keep intensity independent
        // of image luminance so the brightness dial controls it.
        (self.count > 0 && peak >= 12 * self.count)
            .then(|| self.sum.map(|c| (c * 200 / peak) as u8))
    }
}

fn extract(image: &DynamicImage, cfg: DynamicConfig) -> Option<Rgb> {
    let (w, h) = image.dimensions();
    if w == 0 || h == 0 {
        return None;
    }
    match cfg.sampling {
        Sampling::Sample => {
            let center = |size: u32, pct: u8| (size * u32::from(pct) / 100).min(size - 1);
            let x = center(w, cfg.x_percent);
            let y = center(h, cfg.y_percent);
            let mut patch = Bucket::default();
            for row in y.saturating_sub(2)..h.min(y + 3) {
                for col in x.saturating_sub(2)..w.min(x + 3) {
                    patch.add(image.get_pixel(col, row).0);
                }
            }
            patch.color()
        }
        Sampling::Dominant => {
            // Three bits per channel, at most 64 x 64 samples.
            let mut bins = [Bucket::default(); 512];
            for y in (0..h).step_by(h.div_ceil(64) as usize) {
                for x in (0..w).step_by(w.div_ceil(64) as usize) {
                    let pixel = image.get_pixel(x, y).0;
                    let [r, g, b, _] = pixel;
                    if r.max(g).max(b) < 12 {
                        continue;
                    }
                    let index = [r, g, b]
                        .into_iter()
                        .fold(0usize, |n, c| n * 8 + usize::from(c >> 5));
                    bins[index].add(pixel);
                }
            }
            bins.iter().max_by_key(|bin| bin.count)?.color()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::led_config::{LedConfig, LedMode};
    use image::{Rgb as Pixel, RgbImage};

    fn settings(extra: &str) -> DynamicConfig {
        toml::from_str(&format!("source_key = 7\n{extra}")).unwrap()
    }

    #[test]
    fn dominant_ignores_black_and_groups_similar_pixels() {
        let cfg = settings("");
        let mut img = RgbImage::new(10, 10);
        assert_eq!(extract(&img.clone().into(), cfg), None);
        img.put_pixel(1, 1, Pixel([80, 40, 0]));
        img.put_pixel(2, 1, Pixel([84, 42, 0]));
        img.put_pixel(3, 1, Pixel([0, 0, 255]));
        assert_eq!(extract(&img.into(), cfg), Some([200, 100, 0]));
    }

    #[test]
    fn only_source_changes_publish_colors() {
        let leds = DynamicLeds::new(settings("sampling = 'sample'\nx_percent = 38"));
        let mut rx = leds.target.subscribe();
        let image = RgbImage::from_fn(100, 100, |x, _| {
            if x < 42 {
                Pixel([0, 50, 100])
            } else {
                Pixel([255, 0, 0])
            }
        })
        .into();
        leds.observe(6, &image);
        assert!(!rx.has_changed().unwrap());
        leds.observe(7, &image);
        assert_eq!(*rx.borrow_and_update(), Some([0, 100, 200]));
        leds.observe(7, &image);
        leds.observe(7, &DynamicImage::new_rgb8(1, 1));
        assert!(!rx.has_changed().unwrap());
    }

    #[test]
    fn sample_clips_at_edges() {
        let cfg = settings("sampling = 'sample'\nx_percent = 100\ny_percent = 0");
        let img = RgbImage::from_pixel(1, 1, Pixel([24, 12, 0]));
        assert_eq!(extract(&img.into(), cfg), Some([200, 100, 0]));
    }

    #[test]
    fn validates_key_and_coordinates() {
        let mode = |key, x| {
            toml::from_str::<LedConfig>(&format!("[mode.Dynamic]\nsource_key={key}\nx_percent={x}"))
                .unwrap()
                .resolved_colors()
                .mode
        };
        assert!(matches!(mode(9, 100), Some(LedMode::Dynamic(_))));
        assert!(mode(10, 50).is_none());
        assert!(mode(0, 101).is_none());
    }

    #[test]
    fn fades_both_directions() {
        assert_eq!(blend([200, 0, 80], [0, 200, 80], 0.25), [150, 50, 80]);
    }
}
