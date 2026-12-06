use crate::AppWindow;
use slint::{ComponentHandle, SharedString};

#[derive(Clone, Copy)]
pub(super) enum Provider {
    #[cfg(all(windows, feature = "ai-local"))]
    Local,
    #[cfg(feature = "codex-live")]
    Codex,
    #[cfg(feature = "copilot-live")]
    Copilot,
}

impl Provider {
    fn set_status(self, ui: &AppWindow, text: SharedString) {
        match self {
            #[cfg(all(windows, feature = "ai-local"))]
            Self::Local => ui.set_ai_local_status(text),
            #[cfg(feature = "codex-live")]
            Self::Codex => ui.set_codex_status_text(text),
            #[cfg(feature = "copilot-live")]
            Self::Copilot => ui.set_copilot_status_text(text),
        }
    }
}

pub(super) fn copy(ui: &AppWindow, provider: Provider, text: SharedString) {
    #[cfg(windows)]
    {
        static SLOT: Slot = Slot::new();
        let Some(permit) = SLOT.acquire() else {
            provider.set_status(ui, "Clipboard copy already in progress".into());
            return;
        };
        let weak = ui.as_weak();
        // Clipboard contention (including calls into the previous clipboard owner)
        // may stall the OS operation. Never wait for it on the Slint thread.
        match std::thread::Builder::new()
            .name("ai-clipboard-copy".into())
            .spawn(move || {
                let result = arboard::Clipboard::new()
                    .and_then(|mut clipboard| clipboard.set_text(text.as_str()));
                let status = match result {
                    Ok(()) => "Copied to clipboard",
                    Err(arboard::Error::ClipboardOccupied) => "Clipboard is busy. Try Copy again.",
                    Err(_) => "Could not copy the message to the clipboard.",
                };
                let _ = weak.upgrade_in_event_loop(move |ui| {
                    // Release after the UI consumes the result to avoid out-of-order feedback.
                    provider.set_status(&ui, status.into());
                    drop(permit);
                });
            }) {
            Ok(_) => provider.set_status(ui, "Copying…".into()),
            Err(_) => provider.set_status(ui, "Could not start clipboard copy.".into()),
        }
    }
    #[cfg(not(windows))]
    {
        let _ = text;
        provider.set_status(ui, "Copying text requires Windows".into());
    }
}

#[cfg(windows)]
use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(windows)]
struct Slot(AtomicBool);

#[cfg(windows)]
impl Slot {
    const fn new() -> Self {
        Self(AtomicBool::new(false))
    }

    fn acquire(&self) -> Option<Permit<'_>> {
        self.0
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .ok()
            .map(|_| Permit(self))
    }
}

#[cfg(windows)]
struct Permit<'a>(&'a Slot);

#[cfg(windows)]
impl Drop for Permit<'_> {
    fn drop(&mut self) {
        self.0.0.store(false, Ordering::Release);
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn simultaneous_copy_is_rejected_without_waiting_and_slot_reopens() {
        let slot = Slot::new();
        let permit = slot.acquire().unwrap();
        assert!(slot.acquire().is_none());
        drop(permit);
        assert!(slot.acquire().is_some());
    }
}
