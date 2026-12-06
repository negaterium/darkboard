//! Deterministic cursor-to-monitor selection for the global shortcut policy.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Point {
    pub x: i32,
    pub y: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MonitorBounds {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
    pub primary: bool,
}

impl MonitorBounds {
    pub const fn new(left: i32, top: i32, right: i32, bottom: i32, primary: bool) -> Self {
        Self {
            left,
            top,
            right,
            bottom,
            primary,
        }
    }

    fn contains(self, point: Point) -> bool {
        point.x >= self.left && point.x < self.right && point.y >= self.top && point.y < self.bottom
    }

    fn distance_squared(self, point: Point) -> i64 {
        let dx = if point.x < self.left {
            i64::from(self.left) - i64::from(point.x)
        } else if point.x >= self.right {
            i64::from(point.x) - i64::from(self.right) + 1
        } else {
            0
        };
        let dy = if point.y < self.top {
            i64::from(self.top) - i64::from(point.y)
        } else if point.y >= self.bottom {
            i64::from(point.y) - i64::from(self.bottom) + 1
        } else {
            0
        };
        dx.saturating_mul(dx).saturating_add(dy.saturating_mul(dy))
    }
}

/// Select the monitor under the cursor, falling back to the nearest work area.
///
/// Windows monitor rectangles are half-open. If rectangles overlap, the primary monitor wins;
/// otherwise the first descriptor wins. The same ordering is used for equal-distance fallback.
pub fn select_monitor(monitors: &[MonitorBounds], cursor: Point) -> Option<usize> {
    let containing = monitors
        .iter()
        .enumerate()
        .filter(|(_, monitor)| monitor.contains(cursor))
        .min_by_key(|(index, monitor)| (u8::from(!monitor.primary), *index))
        .map(|(index, _)| index);
    if containing.is_some() {
        return containing;
    }

    monitors
        .iter()
        .enumerate()
        .min_by_key(|(index, monitor)| {
            (
                monitor.distance_squared(cursor),
                u8::from(!monitor.primary),
                *index,
            )
        })
        .map(|(index, _)| index)
}

#[cfg(test)]
mod tests {
    use super::{MonitorBounds, Point, select_monitor};

    const PRIMARY: MonitorBounds = MonitorBounds::new(0, 0, 1920, 1080, true);
    const LEFT: MonitorBounds = MonitorBounds::new(-1280, 0, 0, 1024, false);
    const ABOVE: MonitorBounds = MonitorBounds::new(0, -1200, 1920, 0, false);

    #[test]
    fn selects_monitor_containing_cursor_including_negative_coordinates() {
        let monitors = [PRIMARY, LEFT, ABOVE];

        assert_eq!(select_monitor(&monitors, Point { x: 100, y: 100 }), Some(0));
        assert_eq!(
            select_monitor(&monitors, Point { x: -100, y: 100 }),
            Some(1)
        );
        assert_eq!(
            select_monitor(&monitors, Point { x: 100, y: -100 }),
            Some(2)
        );
    }

    #[test]
    fn uses_nearest_work_area_when_cursor_is_in_a_gap() {
        let monitors = [PRIMARY, LEFT];

        assert_eq!(select_monitor(&monitors, Point { x: -1, y: 1100 }), Some(0));
        assert_eq!(
            select_monitor(&monitors, Point { x: -1281, y: 100 }),
            Some(1)
        );
    }

    #[test]
    fn primary_monitor_breaks_equal_distance_ties() {
        let monitors = [
            MonitorBounds::new(0, 0, 100, 100, false),
            MonitorBounds::new(100, 0, 200, 100, true),
        ];

        assert_eq!(select_monitor(&monitors, Point { x: 100, y: 150 }), Some(1));
    }

    #[test]
    fn empty_inventory_has_no_selection() {
        assert_eq!(select_monitor(&[], Point { x: 0, y: 0 }), None);
    }
}
