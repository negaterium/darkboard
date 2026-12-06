//! One-shot bounded Open-Meteo geocoding smoke.

use darkboard_poc::weather_live;
use std::{env, error::Error, time::Duration};

fn main() -> Result<(), Box<dyn Error>> {
    let query = env::args()
        .nth(1)
        .unwrap_or_else(|| "Bucharest".to_string());
    let candidates = weather_live::search_once(&query, Duration::from_secs(12))?;
    println!("query={query} results={}", candidates.len());
    for candidate in candidates {
        println!(
            "{} | {} | {} | timezone={} | input={}",
            candidate.label(),
            candidate.country,
            candidate.admin1,
            candidate.timezone,
            candidate.input()
        );
    }
    Ok(())
}
