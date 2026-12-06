use darkboard_poc::{weather, weather_live};

fn main() {
    let mut args = std::env::args().skip(1);
    let latitude = args
        .next()
        .and_then(|value| value.parse::<f64>().ok())
        .unwrap_or(44.4268);
    let longitude = args
        .next()
        .and_then(|value| value.parse::<f64>().ok())
        .unwrap_or(26.1025);
    let name = args.next().unwrap_or_else(|| "Bucharest".to_string());
    let location = weather::WeatherLocation::new(latitude, longitude, name);
    match weather_live::fetch_once(&location, std::time::Duration::from_secs(12)) {
        Ok(cache) => {
            let path = weather::cache_path();
            match weather::save_cache_atomic(&path, &cache) {
                Ok(()) => {
                    let snapshot = cache
                        .snapshot(weather::now_ms(), 10 * 60 * 1_000)
                        .expect("fresh fetched payload must parse");
                    println!("{}", snapshot.status_label());
                    println!("{} · {}", snapshot.location, snapshot.condition);
                    println!(
                        "{} · {}",
                        snapshot.temperature_label(snapshot.units),
                        snapshot.range_label(snapshot.units)
                    );
                    println!("cache={}", path.display());
                }
                Err(error) => eprintln!("weather cache write failed: {error}"),
            }
        }
        Err(error) => {
            eprintln!("weather fetch failed: {error}");
            std::process::exit(1);
        }
    }
}
