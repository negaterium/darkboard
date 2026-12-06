#![cfg(windows)]

use std::{thread, time::Duration};

use darkboard_poc::hooks::GlobalShortcutOwner;

fn main() -> Result<(), String> {
    let seconds = std::env::args()
        .nth(1)
        .map(|value| value.parse::<u64>())
        .transpose()
        .map_err(|error| format!("invalid duration: {error}"))?
        .unwrap_or(5);

    let owner = GlobalShortcutOwner::start(|| {})?;

    println!(
        "shortcut-spike: hooks installed; listening for {seconds}s (Shift+middle-click toggles)"
    );
    thread::sleep(Duration::from_secs(seconds));

    drop(owner);
    println!("shortcut-spike: stopped; callback did not touch UI");
    Ok(())
}

#[cfg(not(windows))]
fn main() {
    eprintln!("shortcut-spike is Windows-only");
}
