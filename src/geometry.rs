//! Toolkit-free window geometry policy.
//!
//! Coordinates are physical pixels, matching Win32 RECT values. The policy keeps a saved or
//! restored window on the nearest monitor's work area without changing its intended size unless
//! the window is larger than that work area.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl Rect {
    pub const fn new(x: i32, y: i32, width: u32, height: u32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    pub const fn from_edges(left: i32, top: i32, right: i32, bottom: i32) -> Self {
        let width_delta = right.saturating_sub(left);
        let height_delta = bottom.saturating_sub(top);
        let width = if width_delta > 0 {
            width_delta as u32
        } else {
            0
        };
        let height = if height_delta > 0 {
            height_delta as u32
        } else {
            0
        };
        Self::new(left, top, width, height)
    }

    pub fn right(self) -> i32 {
        self.x
            .saturating_add(self.width.min(i32::MAX as u32) as i32)
    }

    pub fn bottom(self) -> i32 {
        self.y
            .saturating_add(self.height.min(i32::MAX as u32) as i32)
    }
}

pub fn clamp_to_work_area(rect: Rect, work_area: Rect) -> Rect {
    let width = rect.width.min(work_area.width);
    let height = rect.height.min(work_area.height);
    let max_x = work_area
        .right()
        .saturating_sub(width.min(i32::MAX as u32) as i32);
    let max_y = work_area
        .bottom()
        .saturating_sub(height.min(i32::MAX as u32) as i32);
    Rect::new(
        rect.x.clamp(work_area.x, max_x.max(work_area.x)),
        rect.y.clamp(work_area.y, max_y.max(work_area.y)),
        width,
        height,
    )
}

pub fn centered_in_work_area(width: u32, height: u32, work_area: Rect) -> Rect {
    let width = width.min(work_area.width);
    let height = height.min(work_area.height);
    let x_offset = work_area.width.saturating_sub(width) / 2;
    let y_offset = work_area.height.saturating_sub(height) / 2;
    Rect::new(
        work_area
            .x
            .saturating_add(x_offset.min(i32::MAX as u32) as i32),
        work_area
            .y
            .saturating_add(y_offset.min(i32::MAX as u32) as i32),
        width,
        height,
    )
}

pub fn scale_for_dpi(rect: Rect, from_dpi: u32, to_dpi: u32) -> Rect {
    let from_dpi = from_dpi.max(1);
    let to_dpi = to_dpi.max(1);
    let width = scale_dimension(rect.width, from_dpi, to_dpi);
    let height = scale_dimension(rect.height, from_dpi, to_dpi);
    let center_x = i64::from(rect.x) + i64::from(rect.width) / 2;
    let center_y = i64::from(rect.y) + i64::from(rect.height) / 2;
    let x = center_x - i64::from(width) / 2;
    let y = center_y - i64::from(height) / 2;
    Rect::new(
        x.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
        y.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
        width,
        height,
    )
}

fn scale_dimension(value: u32, from_dpi: u32, to_dpi: u32) -> u32 {
    ((u64::from(value) * u64::from(to_dpi) + u64::from(from_dpi) / 2) / u64::from(from_dpi))
        .min(u64::from(u32::MAX)) as u32
}

#[cfg(test)]
mod tests {
    use super::{Rect, centered_in_work_area, clamp_to_work_area, scale_for_dpi};

    #[test]
    fn offscreen_rect_is_clamped_to_negative_monitor_work_area() {
        let rect = Rect::new(-2200, -1400, 900, 700);
        let work_area = Rect::new(-1920, -1080, 1920, 1040);

        assert_eq!(
            clamp_to_work_area(rect, work_area),
            Rect::new(-1920, -1080, 900, 700)
        );
    }

    #[test]
    fn oversized_rect_is_reduced_before_position_clamp() {
        let rect = Rect::new(50, 60, 2400, 1600);
        let work_area = Rect::new(0, 0, 1920, 1040);

        assert_eq!(
            clamp_to_work_area(rect, work_area),
            Rect::new(0, 0, 1920, 1040)
        );
    }

    #[test]
    fn centering_uses_work_area_origin_and_excludes_taskbar_space() {
        let work_area = Rect::new(100, 50, 1800, 1000);

        assert_eq!(
            centered_in_work_area(800, 600, work_area),
            Rect::new(600, 250, 800, 600)
        );
    }

    #[test]
    fn dpi_scaling_preserves_center_and_rounds_half_up() {
        let rect = Rect::new(100, 100, 801, 601);

        assert_eq!(
            scale_for_dpi(rect, 96, 144),
            Rect::new(-101, -51, 1202, 902)
        );
    }
}
