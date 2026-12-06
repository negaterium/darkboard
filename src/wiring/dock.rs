use std::{cell::RefCell, rc::Rc};

use darkboard_poc::settings;
use slint::{ComponentHandle, Model};

use crate::{AppWindow, DockItem, DockOverflowAlerts, DockPinRow};

struct DockView {
    catalog: Vec<DockItem>,
    rows: Rc<slint::VecModel<DockPinRow>>,
    path: std::path::PathBuf,
    pins: settings::DockPins,
    writer: Option<settings::DockPinsWriter>,
    needs_save: bool,
}

impl DockView {
    fn publish(&self, ui: &AppWindow) {
        let mut pinned = Vec::new();
        let mut overflow = Vec::new();
        for item in &self.catalog {
            if self.pins.is_pinned(dock_item_id(item)) {
                pinned.push(item.clone());
            } else {
                overflow.push(item.clone());
            }
        }
        ui.set_dock_items(slint::ModelRc::new(slint::VecModel::from(pinned)));
        ui.set_dock_overflow_items(slint::ModelRc::new(slint::VecModel::from(overflow)));
        ui.set_dock_overflow_alerts(DockOverflowAlerts {
            reminders: !self.pins.is_pinned("reminders"),
            water: !self.pins.is_pinned("water"),
            timer: !self.pins.is_pinned("timer"),
            ai: !self.pins.is_pinned("AI"),
            hardware: !self.pins.is_pinned("Performance"),
            home_lab: !self.pins.is_pinned("Home Lab"),
        });
        ui.set_dock_pin_reset_enabled(
            self.needs_save
                || self.catalog.iter().any(|item| {
                    let id = dock_item_id(item);
                    settings::DockPins::is_editable(id) && !self.pins.is_pinned(id)
                }),
        );
        for index in 0..self.rows.row_count() {
            if let Some(mut row) = self.rows.row_data(index) {
                let pinned = self.pins.is_pinned(row.id.as_str());
                if pinned != row.pinned {
                    row.pinned = pinned;
                    self.rows.set_row_data(index, row);
                }
            }
        }
    }

    fn save(&mut self, ui: &AppWindow, pins: settings::DockPins, force: bool) {
        if pins == self.pins && !force {
            return;
        }
        if self.writer.is_none() {
            let weak = ui.as_weak();
            match settings::DockPinsWriter::new(self.path.clone(), move |success| {
                let weak = weak.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak.upgrade() {
                        let reset_enabled = if success {
                            ui.get_dock_pin_rows().iter().any(|row| !row.pinned)
                        } else {
                            true
                        };
                        ui.set_dock_pin_reset_enabled(reset_enabled);
                        ui.set_dock_pin_status(if success {
                            "".into()
                        } else {
                            "Could not save dock shortcuts".into()
                        });
                    }
                });
            }) {
                Ok(writer) => self.writer = Some(writer),
                Err(error) => {
                    darkboard_poc::warn!("could not start dock shortcuts writer: {error}");
                    ui.set_dock_pin_status("Could not save dock shortcuts".into());
                    return;
                }
            }
        }
        self.pins = pins;
        self.needs_save = false;
        if let Some(writer) = &self.writer {
            writer.submit(self.pins.clone());
        }
        self.publish(ui);
        ui.set_dock_pin_status("".into());
    }
}

fn dock_item_id(item: &DockItem) -> &str {
    if item.tab.is_empty() {
        item.action.as_str()
    } else {
        item.tab.as_str()
    }
}

pub(crate) fn wire_dock_preferences(ui: &AppWindow) {
    let path = settings::DockPins::path();
    let (pins, needs_save) = match settings::DockPins::load(&path) {
        Ok(pins) => (pins, false),
        Err(error) => {
            darkboard_poc::warn!("could not load dock shortcuts: {error}");
            ui.set_dock_pin_status("Could not read dock shortcuts. Defaults are active.".into());
            (settings::DockPins::default(), true)
        }
    };
    let catalog: Vec<_> = ui.get_dock_items().iter().collect();
    let rows = Rc::new(slint::VecModel::from_iter(catalog.iter().filter_map(|item| {
        let id = dock_item_id(item);
        settings::DockPins::is_editable(id).then(|| DockPinRow {
            id: id.into(),
            label: item.label.clone(),
            pinned: pins.is_pinned(id),
        })
    })));
    ui.set_dock_pin_rows(slint::ModelRc::from(Rc::clone(&rows)));
    let view = DockView { catalog, rows, path, pins, writer: None, needs_save };
    view.publish(ui);
    let view = Rc::new(RefCell::new(view));
    let pin_view = Rc::clone(&view);
    let weak = ui.as_weak();
    ui.on_dock_pin_changed(move |id, pinned| {
        if let Some(ui) = weak.upgrade() {
            let mut view = pin_view.borrow_mut();
            let mut pins = view.pins.clone();
            pins.set_pinned(id.as_str(), pinned);
            view.save(&ui, pins, false);
        }
    });
    let weak = ui.as_weak();
    ui.on_dock_reset(move || {
        if let Some(ui) = weak.upgrade() {
            view.borrow_mut().save(&ui, settings::DockPins::default(), true);
        }
    });
}
