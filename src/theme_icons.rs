use slint::{Color, Image, LoadImageError};

const WINDOW_ICON: &str = include_str!("../assets/darkboard-window.svg");
#[cfg(any(feature = "shell-live", test))]
const TRAY_ICON: &str = include_str!("../assets/darkboard-tray.svg");

#[derive(Clone, Copy)]
pub(super) struct IconPalette {
    pub light: bool,
    pub accent: Color,
    pub bright: Color,
    pub detail: Color,
}

fn svg_color(color: Color) -> String {
    format!("#{:02x}{:02x}{:02x}", color.red(), color.green(), color.blue())
}

impl IconPalette {
    pub fn window(self) -> Result<Image, LoadImageError> {
        let svg = WINDOW_ICON
            .replace("#55dcff", &svg_color(self.bright))
            .replace("#a595c9", &svg_color(self.accent))
            .replace("#7fe1c2", &svg_color(self.detail));
        let svg = if self.light {
            svg.replace("#14243a", "#f5f8fc")
                .replace("#071521", "#dae5ee")
                .replace("#071925", "#ffffff")
                .replace("#2d526d", "#8e9db0")
        } else {
            svg
        };
        Image::load_from_svg_data(svg.as_bytes())
    }

    #[cfg(any(feature = "shell-live", test))]
    pub fn tray(self, highlighted: bool) -> Result<Image, LoadImageError> {
        let tile = if self.light { "#edf3f9" } else { "#0c1220" };
        let bright = svg_color(self.bright);
        let detail = svg_color(self.detail);
        let (background, glyph, dot) = if highlighted {
            (bright.as_str(), tile, tile)
        } else {
            (tile, bright.as_str(), detail.as_str())
        };
        let svg = TRAY_ICON
            .replace("#0c1220", background)
            .replace("#55dcff", glyph)
            .replace("#d1baff", dot);
        Image::load_from_svg_data(svg.as_bytes())
    }
}

#[cfg(feature = "shell-live")]
#[derive(Default)]
pub(super) struct TrayFlash(slint::Timer);

#[cfg(feature = "shell-live")]
impl TrayFlash {
    pub fn request(self: &std::rc::Rc<Self>, tray: &super::DarkboardTray) {
        use std::{cell::Cell, rc::Rc, time::Duration};

        // A burst shares one short sequence, without changing the tray registration.
        if self.0.running() {
            return;
        }
        tray.set_flash_highlighted(true);
        let weak_tray = tray.as_weak();
        let flash = Rc::downgrade(self);
        let tick = Cell::new(0);
        self.0.start(slint::TimerMode::Repeated, Duration::from_millis(400), move || {
            let Some(flash) = flash.upgrade() else { return };
            let Some(tray) = weak_tray.upgrade() else {
                flash.0.stop();
                return;
            };
            let step = tick.get() + 1;
            tick.set(step);
            tray.set_flash_highlighted(step % 2 == 0);
            if step == 5 {
                flash.0.stop();
            }
        });
    }
}

#[cfg(windows)]
pub(super) fn initialize_taskbar_icon(ui: &super::AppWindow) {
    use slint::{
        ComponentHandle,
        winit_030::{EventResult, WinitWindowAccessor},
    };

    // Slint updates both native icons on a live change, but its window
    // creation path only sets the small one. Publish a fresh image after
    // creation to also initialize the large icon that the taskbar uses.
    let weak = ui.as_weak();
    let mut initialized = false;
    ui.window().on_winit_window_event(move |window, _| {
        if !initialized && window.has_winit_window() {
            initialized = true;
            if let Some(ui) = weak.upgrade() {
                ui.invoke_native_icon_theme_changed();
            }
        }
        EventResult::Propagate
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "shell-live")]
    #[test]
    fn tray_pulses_three_times_without_restarting_for_a_second_notification() {
        use slint::platform;
        use std::{cell::Cell, rc::Rc, time::Duration};

        struct TrayTestClock(Rc<Cell<Duration>>);
        impl platform::Platform for TrayTestClock {
            fn create_window_adapter(
                &self,
            ) -> Result<Rc<dyn platform::WindowAdapter>, slint::PlatformError> {
                Err(slint::PlatformError::Other("No window in tray test".into()))
            }

            fn duration_since_start(&self) -> Duration {
                self.0.get()
            }
        }

        let clock = Rc::new(Cell::new(Duration::ZERO));
        platform::set_platform(Box::new(TrayTestClock(Rc::clone(&clock)))).unwrap();
        let tray = crate::DarkboardTray::new().unwrap();
        let normal = Image::from_rgba8(slint::SharedPixelBuffer::new(1, 1));
        let highlighted = Image::from_rgba8(slint::SharedPixelBuffer::new(2, 2));
        tray.set_native_tray_icon(normal.clone());
        tray.set_highlighted_tray_icon(highlighted.clone());
        assert_eq!(tray.get_displayed_tray_icon(), normal);
        assert_eq!(platform::duration_until_next_timer_update(), None);

        let flash = Rc::new(TrayFlash::default());
        flash.request(&tray);
        assert_eq!(tray.get_displayed_tray_icon(), highlighted);
        for (tick, icon) in [&normal, &highlighted, &normal, &highlighted, &normal]
            .into_iter()
            .enumerate()
        {
            clock.set(Duration::from_millis((tick as u64 + 1) * 400));
            platform::update_timers_and_animations();
            assert_eq!(&tray.get_displayed_tray_icon(), icon);
            if tick == 0 {
                flash.request(&tray);
                assert_eq!(&tray.get_displayed_tray_icon(), icon);
            }
        }
        assert_eq!(platform::duration_until_next_timer_update(), None);
        flash.request(&tray);
        assert_eq!(tray.get_displayed_tray_icon(), highlighted);
    }

    #[test]
    fn themed_images_contain_palette_colors_at_native_icon_sizes() {
        for (light, accent, bright, detail) in [
            (false, 0xffb79aff, 0xffd9c7ff, 0xff45e3c5),
            (true, 0xffb20012, 0xff8e0010, 0xff147451),
        ] {
            let palette = IconPalette {
                light,
                accent: Color::from_argb_encoded(accent),
                bright: Color::from_argb_encoded(bright),
                detail: Color::from_argb_encoded(detail),
            };
            for (image, size) in [(palette.window(), 256), (palette.tray(false), 32)] {
                let pixels = image.unwrap().to_rgba8().unwrap();
                assert_eq!((pixels.width(), pixels.height()), (size, size));
                let expected = bright.to_be_bytes();
                assert!(pixels.as_slice().iter().any(|pixel| {
                    [pixel.a, pixel.r, pixel.g, pixel.b] == expected
                }));
            }
            let normal = palette.tray(false).unwrap().to_rgba8().unwrap();
            let highlighted = palette.tray(true).unwrap().to_rgba8().unwrap();
            let expected = bright.to_be_bytes();
            // Top edge of the tile switches to the accent; transparent corners stay put.
            let tile_pixel = 3 * 32 + 16;
            let pixel = highlighted.as_slice()[tile_pixel];
            assert_eq!([pixel.a, pixel.r, pixel.g, pixel.b], expected);
            assert_ne!(normal.as_slice()[tile_pixel], pixel);
            assert_eq!(normal.as_slice()[0], highlighted.as_slice()[0]);
        }
    }
}
