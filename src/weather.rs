//! Open-Meteo response and cache contract.
//!
//! The parser is intentionally independent of the network transport. A future
//! WinHTTP worker can fetch a response and hand the JSON plus its timestamp to
//! this module; the UI only receives a typed snapshot with explicit freshness.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    fs::{self, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

const CACHE_SCHEMA_VERSION: u32 = 1;
const MAX_TIMEZONE_CHARS: usize = 64;
pub const REFRESH_INTERVAL_MS: u64 = 10 * 60 * 1_000;

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub enum WeatherUnits {
    #[default]
    Metric,
    Imperial,
}

impl WeatherUnits {
    pub fn label(self) -> &'static str {
        match self {
            Self::Metric => "Metric",
            Self::Imperial => "Imperial",
        }
    }

    pub fn parse(value: &str) -> Self {
        if value.trim().eq_ignore_ascii_case("imperial") {
            Self::Imperial
        } else {
            Self::Metric
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct WeatherLocation {
    pub latitude: f64,
    pub longitude: f64,
    pub name: String,
    #[serde(default)]
    pub country: String,
    #[serde(default = "default_timezone")]
    pub timezone: String,
    #[serde(default)]
    pub units: WeatherUnits,
}

impl WeatherLocation {
    pub fn new(latitude: f64, longitude: f64, name: impl Into<String>) -> Self {
        Self {
            latitude,
            longitude,
            name: name.into(),
            country: String::new(),
            timezone: default_timezone(),
            units: WeatherUnits::Metric,
        }
    }

    pub fn coordinates_label(&self) -> String {
        let latitude_hemisphere = if self.latitude.is_sign_negative() {
            "S"
        } else {
            "N"
        };
        let longitude_hemisphere = if self.longitude.is_sign_negative() {
            "W"
        } else {
            "E"
        };
        format!(
            "{:.4}° {latitude_hemisphere}, {:.4}° {longitude_hemisphere}",
            self.latitude.abs(),
            self.longitude.abs()
        )
    }

    fn label(&self) -> String {
        if self.country.trim().is_empty() {
            self.name.clone()
        } else {
            format!("{}, {}", self.name, self.country)
        }
    }
}

fn default_timezone() -> String {
    "auto".to_string()
}

/// Keeps the timezone value safe for the provider query and cache. Open-Meteo
/// accepts `auto` or an IANA timezone name; anything else falls back to the
/// provider's automatic lookup instead of entering a URL unsafely.
pub(crate) fn normalize_timezone(value: &str) -> String {
    let value = value.trim();
    if value.eq_ignore_ascii_case("auto") {
        return "auto".to_string();
    }
    if value.is_empty() || value.chars().count() > MAX_TIMEZONE_CHARS {
        return default_timezone();
    }
    if value.bytes().all(|byte| {
        byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'_' | b'+' | b'-' | b'.')
    }) {
        value.to_string()
    } else {
        default_timezone()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WeatherStatus {
    Unconfigured,
    Fresh,
    Stale,
    Offline,
    Malformed,
}

pub const FORECAST_DAYS: usize = 5;
pub const HOURLY_POINTS: usize = 12;
pub const MAX_GEOCODING_RESULTS: usize = 5;
const MAX_LOCATION_TEXT_CHARS: usize = 128;

#[derive(Clone, Debug, PartialEq)]
pub struct WeatherLocationCandidate {
    pub name: String,
    pub country: String,
    pub admin1: String,
    pub latitude: f64,
    pub longitude: f64,
    pub timezone: String,
}

fn bounded_location_text(value: &str) -> String {
    value.chars().take(MAX_LOCATION_TEXT_CHARS).collect()
}

impl WeatherLocationCandidate {
    pub fn label(&self) -> String {
        let mut parts = vec![self.name.clone()];
        if !self.admin1.trim().is_empty() {
            parts.push(self.admin1.clone());
        }
        if !self.country.trim().is_empty() {
            parts.push(self.country.clone());
        }
        format!(
            "{} · {:.4}, {:.4}",
            parts.join(", "),
            self.latitude,
            self.longitude
        )
    }

    pub fn to_location(&self) -> WeatherLocation {
        let mut location = WeatherLocation::new(self.latitude, self.longitude, &self.name);
        location.country = self.country.clone();
        location.timezone = normalize_timezone(&self.timezone);
        location
    }

    pub fn input(&self) -> String {
        format!("{:.4}, {:.4}, {}", self.latitude, self.longitude, self.name)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct WeatherForecastDay {
    pub date: String,
    pub condition: String,
    pub high: Option<f64>,
    pub low: Option<f64>,
    pub precipitation_probability: Option<f64>,
    pub wind_speed: Option<f64>,
}

impl WeatherForecastDay {
    pub fn label(&self, units: WeatherUnits) -> String {
        let high = self
            .high
            .map_or_else(|| "—".to_string(), |value| format_temperature(value, units));
        let low = self
            .low
            .map_or_else(|| "—".to_string(), |value| format_temperature(value, units));
        let rain = self
            .precipitation_probability
            .map_or_else(|| "—".to_string(), |value| format!("{value:.0}%"));
        let wind = self
            .wind_speed
            .map_or_else(|| "—".to_string(), |value| format_wind(value, units));
        format!(
            "{} · {} · {} / {} · rain {} · wind {}",
            self.date, self.condition, high, low, rain, wind
        )
    }

    pub fn weekday_label(&self) -> String {
        let Some((year, month, day)) = parse_iso_date(&self.date) else {
            return self.date.clone();
        };
        let weekday = weekday_index(year, month, day);
        ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"][weekday].to_string()
    }

    pub fn icon(&self) -> &'static str {
        weather_symbol(&self.condition)
    }

    pub fn glyph_key(&self) -> &'static str {
        weather_glyph_key(&self.condition)
    }

    pub fn temperature_range(&self, units: WeatherUnits) -> String {
        match (self.high, self.low) {
            (Some(high), Some(low)) => format!(
                "{} / {}",
                format_temperature(high, units),
                format_temperature(low, units)
            ),
            _ => "— / —".to_string(),
        }
    }

    pub fn details_label(&self, units: WeatherUnits) -> String {
        let rain = self
            .precipitation_probability
            .map_or_else(|| "Rain —".to_string(), |value| format!("Rain {value:.0}%"));
        let wind = self.wind_speed.map_or_else(
            || "Wind —".to_string(),
            |value| format!("Wind {}", format_wind(value, units)),
        );
        format!("{rain} · {wind}")
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct WeatherHourlyPoint {
    pub time: String,
    pub temperature: Option<f64>,
    pub condition: String,
    pub precipitation_probability: Option<f64>,
    pub wind_speed: Option<f64>,
}

impl WeatherHourlyPoint {
    pub fn label(&self, units: WeatherUnits) -> String {
        let time = self
            .time
            .rsplit_once('T')
            .map_or(self.time.as_str(), |(_, value)| value);
        let temperature = self
            .temperature
            .map_or_else(|| "—".to_string(), |value| format_temperature(value, units));
        let rain = self
            .precipitation_probability
            .map_or_else(|| "—".to_string(), |value| format!("{value:.0}%"));
        let wind = self
            .wind_speed
            .map_or_else(|| "—".to_string(), |value| format_wind(value, units));
        format!(
            "{time} · {} · {temperature} · rain {rain} · wind {wind}",
            self.condition
        )
    }

    pub fn time_label(&self) -> String {
        let time = self
            .time
            .rsplit_once('T')
            .map_or(self.time.as_str(), |(_, value)| value);
        time.get(..5).unwrap_or(time).to_string()
    }

    pub fn icon(&self) -> &'static str {
        weather_symbol(&self.condition)
    }

    pub fn glyph_key(&self) -> &'static str {
        weather_glyph_key(&self.condition)
    }

    pub fn temperature_label(&self, units: WeatherUnits) -> String {
        self.temperature
            .map_or_else(|| "—".to_string(), |value| format_temperature(value, units))
    }

    pub fn rain_label(&self) -> String {
        self.precipitation_probability
            .map_or_else(|| "—".to_string(), |value| format!("{value:.0}%"))
    }

    pub fn wind_label(&self, units: WeatherUnits) -> String {
        self.wind_speed
            .map_or_else(|| "—".to_string(), |value| format_wind(value, units))
    }
}

impl WeatherStatus {
    fn label(self) -> &'static str {
        match self {
            Self::Unconfigured => "unconfigured",
            Self::Fresh => "fresh",
            Self::Stale => "stale",
            Self::Offline => "offline",
            Self::Malformed => "malformed",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct WeatherSnapshot {
    pub status: WeatherStatus,
    pub units: WeatherUnits,
    pub location: String,
    pub timezone: String,
    pub condition: String,
    pub temperature: Option<f64>,
    pub feels_like: Option<f64>,
    pub humidity: Option<f64>,
    pub wind_speed: Option<f64>,
    pub wind_direction: Option<f64>,
    pub precipitation: Option<f64>,
    pub pressure: Option<f64>,
    pub cloud_cover: Option<f64>,
    pub uv_index: Option<f64>,
    pub sunrise: Option<String>,
    pub sunset: Option<String>,
    pub peak_rain_probability: Option<f64>,
    pub high: Option<f64>,
    pub low: Option<f64>,
    pub observed_at: String,
    pub age_minutes: Option<u64>,
    fetched_at_ms: Option<u64>,
    pub forecast: Vec<WeatherForecastDay>,
    pub hourly: Vec<WeatherHourlyPoint>,
}

impl WeatherSnapshot {
    pub fn unconfigured() -> Self {
        Self::unconfigured_at("Set up a weather location")
    }

    pub fn unconfigured_at(location: impl Into<String>) -> Self {
        Self::unconfigured_at_with_units(location, WeatherUnits::Metric)
    }

    pub fn unconfigured_at_with_units(location: impl Into<String>, units: WeatherUnits) -> Self {
        Self {
            status: WeatherStatus::Unconfigured,
            units,
            location: location.into(),
            timezone: default_timezone(),
            condition: "Weather is not configured".to_string(),
            temperature: None,
            feels_like: None,
            humidity: None,
            wind_speed: None,
            wind_direction: None,
            precipitation: None,
            pressure: None,
            cloud_cover: None,
            uv_index: None,
            sunrise: None,
            sunset: None,
            peak_rain_probability: None,
            high: None,
            low: None,
            observed_at: String::new(),
            age_minutes: None,
            fetched_at_ms: None,
            forecast: Vec::new(),
            hourly: Vec::new(),
        }
    }

    pub fn offline(location: impl Into<String>) -> Self {
        Self::offline_with_units(location, WeatherUnits::Metric)
    }

    pub fn offline_with_units(location: impl Into<String>, units: WeatherUnits) -> Self {
        let mut snapshot = Self::unconfigured_at_with_units("Set up a weather location", units);
        snapshot.status = WeatherStatus::Offline;
        snapshot.location = location.into();
        snapshot.condition = "Weather provider unavailable".to_string();
        snapshot
    }

    pub fn malformed(location: impl Into<String>) -> Self {
        Self::malformed_with_units(location, WeatherUnits::Metric)
    }

    pub fn malformed_with_units(location: impl Into<String>, units: WeatherUnits) -> Self {
        let mut snapshot = Self::unconfigured_at_with_units("Saved weather location", units);
        snapshot.status = WeatherStatus::Malformed;
        snapshot.location = location.into();
        snapshot.condition = "Weather data could not be read".to_string();
        snapshot
    }

    pub fn status_label(&self) -> String {
        match (self.status, self.age_minutes) {
            (WeatherStatus::Fresh, Some(0)) => "Updated just now".to_string(),
            (WeatherStatus::Fresh, Some(1)) => "Updated 1 min ago".to_string(),
            (WeatherStatus::Fresh, Some(age)) => format!("Updated {age} min ago"),
            (WeatherStatus::Stale, Some(age)) => format!("Stale · {age} min old"),
            (status, _) => format!("Weather {}", status.label()),
        }
    }

    /// Whether the snapshot carries enough data to build an Ask AI context.
    /// Only an unconfigured snapshot is unavailable; stale, offline, and
    /// malformed snapshots still describe a configured location.
    pub fn context_available(&self) -> bool {
        self.status != WeatherStatus::Unconfigured
    }

    pub fn update_age(&mut self, now_ms: u64, stale_after_ms: u64) {
        if let Some(fetched_at_ms) = self.fetched_at_ms {
            let age_ms = now_ms.saturating_sub(fetched_at_ms);
            self.age_minutes = Some(age_ms / 60_000);
            if age_ms >= stale_after_ms {
                self.status = WeatherStatus::Stale;
            }
        }
    }

    pub fn condition_icon(&self) -> &'static str {
        weather_symbol(&self.condition)
    }

    pub fn condition_glyph_key(&self) -> &'static str {
        weather_glyph_key(&self.condition)
    }

    pub fn feels_like_label(&self, units: WeatherUnits) -> String {
        self.feels_like
            .map_or_else(|| "—".to_string(), |value| format_temperature(value, units))
    }

    pub fn humidity_label(&self) -> String {
        self.humidity
            .map_or_else(|| "—".to_string(), |value| format!("{value:.0}%"))
    }

    pub fn wind_label(&self, units: WeatherUnits) -> String {
        let Some(speed) = self.wind_speed else {
            return "—".to_string();
        };
        let direction = self
            .wind_direction
            .map_or_else(String::new, |value| format!(" · {value:.0}°"));
        format!("{}{direction}", format_wind(speed, units))
    }

    pub fn peak_rain_value_label(&self) -> String {
        self.peak_rain_probability
            .map_or_else(|| "—".to_string(), |value| format!("{value:.0}%"))
    }

    pub fn uv_label(&self) -> String {
        self.uv_index
            .map_or_else(|| "—".to_string(), |value| format!("{value:.1}"))
    }

    pub fn pressure_label(&self) -> String {
        self.pressure
            .map_or_else(|| "—".to_string(), |value| format!("{value:.1} hPa"))
    }

    pub fn cloud_cover_label(&self) -> String {
        self.cloud_cover
            .map_or_else(|| "—".to_string(), |value| format!("{value:.0}%"))
    }

    pub fn sun_times_label(&self) -> String {
        match (&self.sunrise, &self.sunset) {
            (Some(sunrise), Some(sunset)) => {
                format!("{} · {}", local_time(sunrise), local_time(sunset))
            }
            _ => "—".to_string(),
        }
    }

    pub fn temperature_label(&self, units: WeatherUnits) -> String {
        self.temperature.map_or_else(
            || "—°".to_string(),
            |value| format_temperature(value, units),
        )
    }

    pub fn range_label(&self, units: WeatherUnits) -> String {
        match (self.high, self.low) {
            (Some(high), Some(low)) => {
                format!(
                    "High {} · Low {}",
                    format_temperature(high, units),
                    format_temperature(low, units)
                )
            }
            _ => "High — · Low —".to_string(),
        }
    }

    pub fn details_label(&self, units: WeatherUnits) -> String {
        let feels = self.feels_like.map_or_else(
            || "Feels —".to_string(),
            |value| format!("Feels {}", format_temperature(value, units)),
        );
        let humidity = self.humidity.map_or_else(
            || "Humidity —".to_string(),
            |value| format!("Humidity {value:.0}%"),
        );
        let wind = self.wind_speed.map_or_else(
            || "Wind —".to_string(),
            |value| {
                let direction = self
                    .wind_direction
                    .map_or_else(String::new, |degrees| format!(" @ {degrees:.0}°"));
                format!("Wind {}{}", format_wind(value, units), direction)
            },
        );
        format!("{feels} · {humidity} · {wind}")
    }

    pub fn forecast_rows(&self) -> Vec<String> {
        if self.forecast.is_empty() {
            return vec!["Forecast unavailable".to_string()];
        }
        self.forecast
            .iter()
            .map(|day| day.label(self.units))
            .collect()
    }

    /// Compact labels for the Dashboard forecast strip.
    ///
    /// The Weather tab keeps the full diagnostic rows (rain/wind and the
    /// source date). The overview cards have a fixed width, so they only show
    /// the month/day suffix and the high/low range to avoid forcing a wider
    /// layout or wrapping into unreadable cells.
    pub fn compact_forecast_rows(&self) -> Vec<String> {
        if self.forecast.is_empty() {
            return vec!["Forecast unavailable".to_string()];
        }
        self.forecast
            .iter()
            .take(5)
            .map(|day| {
                let date = day.date.get(5..).unwrap_or(day.date.as_str());
                let range = match (day.high, day.low) {
                    (Some(high), Some(low)) => {
                        format_temperature(high, self.units)
                            + " / "
                            + &format_temperature(low, self.units)
                    }
                    _ => "— / —".to_string(),
                };
                format!("{date}  {}\n{range}", day.icon())
            })
            .collect()
    }

    pub fn compact_forecast_dates(&self) -> Vec<String> {
        if self.forecast.is_empty() {
            return vec!["—".to_string()];
        }
        self.forecast
            .iter()
            .take(5)
            .map(|day| day.date.get(5..).unwrap_or(day.date.as_str()).to_string())
            .collect()
    }

    pub fn compact_forecast_ranges(&self) -> Vec<String> {
        if self.forecast.is_empty() {
            return vec!["— / —".to_string()];
        }
        self.forecast
            .iter()
            .take(5)
            .map(|day| match (day.high, day.low) {
                (Some(high), Some(low)) => format!(
                    "{} / {}",
                    format_temperature(high, self.units),
                    format_temperature(low, self.units)
                ),
                _ => "— / —".to_string(),
            })
            .collect()
    }

    pub fn forecast_day_labels(&self) -> Vec<String> {
        if self.forecast.is_empty() {
            return vec!["Forecast".to_string()];
        }
        self.forecast
            .iter()
            .map(WeatherForecastDay::weekday_label)
            .collect()
    }

    pub fn forecast_icons(&self) -> Vec<String> {
        if self.forecast.is_empty() {
            return vec!["cloud".to_string()];
        }
        self.forecast
            .iter()
            .map(|day| day.glyph_key().to_string())
            .collect()
    }

    pub fn forecast_conditions(&self) -> Vec<String> {
        if self.forecast.is_empty() {
            return vec!["Unavailable".to_string()];
        }
        self.forecast
            .iter()
            .map(|day| day.condition.clone())
            .collect()
    }

    pub fn forecast_ranges(&self) -> Vec<String> {
        if self.forecast.is_empty() {
            return vec!["— / —".to_string()];
        }
        self.forecast
            .iter()
            .map(|day| day.temperature_range(self.units))
            .collect()
    }

    pub fn forecast_details(&self) -> Vec<String> {
        if self.forecast.is_empty() {
            return vec!["Rain — · Wind —".to_string()];
        }
        self.forecast
            .iter()
            .map(|day| day.details_label(self.units))
            .collect()
    }

    pub fn hourly_times(&self) -> Vec<String> {
        if self.hourly.is_empty() {
            return vec!["—".to_string()];
        }
        self.hourly
            .iter()
            .map(WeatherHourlyPoint::time_label)
            .collect()
    }

    pub fn hourly_icons(&self) -> Vec<String> {
        if self.hourly.is_empty() {
            return vec!["cloud".to_string()];
        }
        self.hourly
            .iter()
            .map(|point| point.glyph_key().to_string())
            .collect()
    }

    pub fn hourly_temperatures(&self) -> Vec<String> {
        if self.hourly.is_empty() {
            return vec!["—".to_string()];
        }
        self.hourly
            .iter()
            .map(|point| point.temperature_label(self.units))
            .collect()
    }

    pub fn hourly_rain(&self) -> Vec<String> {
        if self.hourly.is_empty() {
            return vec!["—".to_string()];
        }
        self.hourly
            .iter()
            .map(WeatherHourlyPoint::rain_label)
            .collect()
    }

    pub fn hourly_wind(&self) -> Vec<String> {
        if self.hourly.is_empty() {
            return vec!["—".to_string()];
        }
        self.hourly
            .iter()
            .map(|point| point.wind_label(self.units))
            .collect()
    }

    pub fn hourly_rows(&self) -> Vec<String> {
        if self.hourly.is_empty() {
            return vec!["Hourly forecast unavailable".to_string()];
        }
        self.hourly
            .iter()
            .map(|point| point.label(self.units))
            .collect()
    }

    pub fn peak_rain_label(&self) -> String {
        let Some(point) = self
            .hourly
            .iter()
            .filter(|point| point.precipitation_probability.is_some())
            .max_by(|left, right| {
                left.precipitation_probability
                    .unwrap_or_default()
                    .total_cmp(&right.precipitation_probability.unwrap_or_default())
            })
        else {
            return "Peak rain unavailable".to_string();
        };
        let probability = point.precipitation_probability.unwrap_or_default();
        let time = point
            .time
            .rsplit_once('T')
            .map_or(point.time.as_str(), |(_, value)| value);
        format!("Peak rain · {probability:.0}% at {time}")
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct WeatherCache {
    pub schema_version: u32,
    pub location: WeatherLocation,
    pub fetched_at_ms: u64,
    pub payload: Value,
}

impl WeatherCache {
    pub fn new(location: WeatherLocation, fetched_at_ms: u64, payload: Value) -> Self {
        let mut location = location;
        location.timezone = normalize_timezone(&location.timezone);
        Self {
            schema_version: CACHE_SCHEMA_VERSION,
            location,
            fetched_at_ms,
            payload,
        }
    }

    pub fn snapshot(&self, now_ms: u64, stale_after_ms: u64) -> Result<WeatherSnapshot, String> {
        parse_payload(
            &self.payload,
            &self.location,
            self.fetched_at_ms,
            now_ms,
            stale_after_ms,
        )
    }

    fn matches_forecast(&self, location: &WeatherLocation) -> bool {
        // Ignore JSON round-trip error far below the precision sent to the provider.
        (self.location.latitude - location.latitude).abs() < 1e-10
            && (self.location.longitude - location.longitude).abs() < 1e-10
            && self.location.units == location.units
            && (self.location.timezone == location.timezone
                || (location.timezone == "auto"
                    && self.payload.get("timezone").and_then(Value::as_str)
                        == Some(self.location.timezone.as_str())))
    }
}

pub fn cache_path() -> PathBuf {
    crate::settings::settings_path().with_file_name("weather.json")
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u128::from(u64::MAX)) as u64
}

pub fn load_cache(path: &Path) -> Option<WeatherCache> {
    let contents = fs::read_to_string(path).ok()?;
    let cache = serde_json::from_str::<WeatherCache>(&contents).ok()?;
    (cache.schema_version == CACHE_SCHEMA_VERSION).then_some(cache)
}

pub fn load_cached(path: &Path, now_ms: u64, stale_after_ms: u64) -> WeatherSnapshot {
    let contents = match fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return WeatherSnapshot::unconfigured();
        }
        Err(_) => return WeatherSnapshot::offline("Saved weather location"),
    };
    let cache: WeatherCache = match serde_json::from_str::<WeatherCache>(&contents) {
        Ok(cache) if cache.schema_version == CACHE_SCHEMA_VERSION => cache,
        Ok(_) | Err(_) => return WeatherSnapshot::malformed("Saved weather location"),
    };
    if cache.payload.is_null() {
        return WeatherSnapshot::unconfigured_at_with_units(
            cache.location.label(),
            cache.location.units,
        );
    }
    cache.snapshot(now_ms, stale_after_ms).unwrap_or_else(|_| {
        WeatherSnapshot::malformed_with_units(cache.location.label(), cache.location.units)
    })
}

pub fn load_location(path: &Path) -> Option<WeatherLocation> {
    load_cache(path).map(|cache| cache.location)
}

pub fn save_location(path: &Path, location: &WeatherLocation) -> io::Result<()> {
    let (fetched_at_ms, payload) =
        if let Some(cache) = load_cache(path).filter(|cache| cache.matches_forecast(location)) {
            (cache.fetched_at_ms, cache.payload)
        } else {
            (0, Value::Null)
        };
    save_cache_atomic(
        path,
        &WeatherCache::new(location.clone(), fetched_at_ms, payload),
    )
}

#[cfg(feature = "weather-live")]
pub(crate) fn load_offline(
    path: &Path,
    location: &WeatherLocation,
    now_ms: u64,
) -> WeatherSnapshot {
    if let Some(mut snapshot) = load_cache(path)
        .filter(|cache| cache.matches_forecast(location))
        .and_then(|mut cache| {
            cache.location = location.clone();
            cache.snapshot(now_ms, REFRESH_INTERVAL_MS).ok()
        })
    {
        snapshot.status = WeatherStatus::Stale;
        snapshot
    } else {
        WeatherSnapshot::offline_with_units(location.label(), location.units)
    }
}

pub fn location_input(location: &WeatherLocation) -> String {
    format!(
        "{:.4}, {:.4}, {}",
        location.latitude, location.longitude, location.name
    )
}

pub fn parse_location_input(input: &str) -> Result<WeatherLocation, String> {
    let mut parts = input.splitn(3, ',').map(str::trim);
    let latitude = parts
        .next()
        .ok_or("latitude is required")?
        .parse::<f64>()
        .map_err(|_| "latitude must be a number")?;
    let longitude = parts
        .next()
        .ok_or("longitude is required")?
        .parse::<f64>()
        .map_err(|_| "longitude must be a number")?;
    if !latitude.is_finite() || !(-90.0..=90.0).contains(&latitude) {
        return Err("latitude must be between -90 and 90".to_string());
    }
    if !longitude.is_finite() || !(-180.0..=180.0).contains(&longitude) {
        return Err("longitude must be between -180 and 180".to_string());
    }
    let name = parts
        .next()
        .filter(|value| !value.is_empty())
        .unwrap_or("Saved location");
    Ok(WeatherLocation::new(latitude, longitude, name))
}

pub fn parse_geocoding_payload(payload: &Value) -> Result<Vec<WeatherLocationCandidate>, String> {
    let results = payload
        .get("results")
        .and_then(Value::as_array)
        .ok_or("geocoding payload is missing results")?;
    let mut candidates = Vec::with_capacity(MAX_GEOCODING_RESULTS);
    for result in results.iter().take(MAX_GEOCODING_RESULTS) {
        let Some(result) = result.as_object() else {
            continue;
        };
        let Some(name) = result.get("name").and_then(Value::as_str).map(str::trim) else {
            continue;
        };
        let Some(latitude) = result.get("latitude").and_then(Value::as_f64) else {
            continue;
        };
        let Some(longitude) = result.get("longitude").and_then(Value::as_f64) else {
            continue;
        };
        if name.is_empty()
            || !latitude.is_finite()
            || !(-90.0..=90.0).contains(&latitude)
            || !longitude.is_finite()
            || !(-180.0..=180.0).contains(&longitude)
        {
            continue;
        }
        let candidate = WeatherLocationCandidate {
            name: bounded_location_text(name),
            country: bounded_location_text(
                result
                    .get("country")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .trim(),
            ),
            admin1: bounded_location_text(
                result
                    .get("admin1")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .trim(),
            ),
            latitude,
            longitude,
            timezone: result
                .get("timezone")
                .and_then(Value::as_str)
                .map(normalize_timezone)
                .unwrap_or_else(default_timezone),
        };
        if !candidates.iter().any(|old: &WeatherLocationCandidate| {
            old.name.eq_ignore_ascii_case(&candidate.name)
                && (old.latitude - candidate.latitude).abs() < 0.000_001
                && (old.longitude - candidate.longitude).abs() < 0.000_001
        }) {
            candidates.push(candidate);
        }
    }
    if candidates.is_empty() {
        return Err("geocoding returned no valid locations".to_string());
    }
    Ok(candidates)
}

pub fn save_cache_atomic(path: &Path, cache: &WeatherCache) -> io::Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let temporary = path.with_extension(format!("json.tmp.{}.{}", std::process::id(), now_ms()));
    let bytes = serde_json::to_vec_pretty(cache).map_err(io::Error::other)?;
    let result = (|| {
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&temporary)?;
        file.write_all(&bytes)?;
        file.flush()?;
        file.sync_all()?;
        fs::rename(&temporary, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

fn parse_payload(
    payload: &Value,
    location: &WeatherLocation,
    fetched_at_ms: u64,
    now_ms: u64,
    stale_after_ms: u64,
) -> Result<WeatherSnapshot, String> {
    let root = payload
        .as_object()
        .ok_or("weather payload is not an object")?;
    let current = root
        .get("current")
        .and_then(Value::as_object)
        .ok_or("weather payload is missing current")?;
    let temperature_units = match payload
        .pointer("/current_units/temperature_2m")
        .and_then(Value::as_str)
    {
        Some("°C") => Some(WeatherUnits::Metric),
        Some("°F") => Some(WeatherUnits::Imperial),
        _ => None,
    };
    let wind_units = match payload
        .pointer("/current_units/wind_speed_10m")
        .and_then(Value::as_str)
    {
        Some("km/h") => Some(WeatherUnits::Metric),
        Some("mp/h" | "mph") => Some(WeatherUnits::Imperial),
        _ => None,
    };
    if [temperature_units, wind_units]
        .into_iter()
        .flatten()
        .any(|units| units != location.units)
    {
        return Err("weather payload units do not match the location".to_string());
    }
    let daily = root
        .get("daily")
        .and_then(Value::as_object)
        .ok_or("weather payload is missing daily")?;
    let times = daily
        .get("time")
        .and_then(Value::as_array)
        .ok_or("weather payload is missing daily time")?;
    if times.is_empty() {
        return Err("weather payload has no daily rows".to_string());
    }

    let high = first_number(daily.get("temperature_2m_max"));
    let low = first_number(daily.get("temperature_2m_min"));
    if high.is_none() || low.is_none() {
        return Err("weather payload is missing daily temperatures".to_string());
    }
    let temperature = number(current, "temperature_2m");
    let condition = current
        .get("weather_code")
        .and_then(Value::as_i64)
        .map(weather_code_label)
        .unwrap_or_else(|| "Condition unavailable".to_string());

    let forecast = parse_forecast(daily);
    let hourly = parse_hourly(root, current.get("time").and_then(Value::as_str));
    let peak_rain_probability = hourly
        .iter()
        .filter_map(|point| point.precipitation_probability)
        .max_by(f64::total_cmp);
    let timezone = root
        .get("timezone")
        .and_then(Value::as_str)
        .map(normalize_timezone)
        .unwrap_or_else(|| normalize_timezone(&location.timezone));

    let mut snapshot = WeatherSnapshot {
        status: WeatherStatus::Fresh,
        units: location.units,
        location: location.label(),
        timezone,
        condition,
        temperature,
        feels_like: number(current, "apparent_temperature"),
        humidity: number(current, "relative_humidity_2m"),
        wind_speed: number(current, "wind_speed_10m"),
        wind_direction: number(current, "wind_direction_10m"),
        precipitation: number(current, "precipitation"),
        pressure: number(current, "pressure_msl"),
        cloud_cover: number(current, "cloud_cover"),
        uv_index: first_number(daily.get("uv_index_max")),
        sunrise: first_string(daily.get("sunrise")),
        sunset: first_string(daily.get("sunset")),
        peak_rain_probability,
        high,
        low,
        observed_at: current
            .get("time")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        age_minutes: None,
        fetched_at_ms: Some(fetched_at_ms),
        forecast,
        hourly,
    };
    snapshot.update_age(now_ms, stale_after_ms);
    Ok(snapshot)
}

fn parse_forecast(daily: &serde_json::Map<String, Value>) -> Vec<WeatherForecastDay> {
    let Some(times) = daily.get("time").and_then(Value::as_array) else {
        return Vec::new();
    };
    let max_values = daily.get("temperature_2m_max").and_then(Value::as_array);
    let min_values = daily.get("temperature_2m_min").and_then(Value::as_array);
    let code_values = daily.get("weather_code").and_then(Value::as_array);
    let rain_values = daily
        .get("precipitation_probability_max")
        .and_then(Value::as_array);
    let wind_values = daily.get("wind_speed_10m_max").and_then(Value::as_array);
    times
        .iter()
        .take(FORECAST_DAYS)
        .enumerate()
        .filter_map(|(index, date)| {
            let date = date.as_str()?.trim();
            if date.is_empty() {
                return None;
            }
            Some(WeatherForecastDay {
                date: date.to_string(),
                condition: code_values
                    .and_then(|values| values.get(index))
                    .and_then(Value::as_i64)
                    .map(weather_code_label)
                    .unwrap_or_else(|| "Condition unavailable".to_string()),
                high: array_number(max_values, index),
                low: array_number(min_values, index),
                precipitation_probability: array_number(rain_values, index),
                wind_speed: array_number(wind_values, index),
            })
        })
        .collect()
}

fn parse_hourly(
    root: &serde_json::Map<String, Value>,
    current_time: Option<&str>,
) -> Vec<WeatherHourlyPoint> {
    let Some(hourly) = root.get("hourly").and_then(Value::as_object) else {
        return Vec::new();
    };
    let Some(times) = hourly.get("time").and_then(Value::as_array) else {
        return Vec::new();
    };
    let start = current_time
        .and_then(|current| {
            times
                .iter()
                .position(|value| value.as_str().is_some_and(|time| time >= current))
        })
        .unwrap_or(0);
    let temperatures = hourly.get("temperature_2m").and_then(Value::as_array);
    let codes = hourly.get("weather_code").and_then(Value::as_array);
    let rain = hourly
        .get("precipitation_probability")
        .and_then(Value::as_array);
    let wind = hourly.get("wind_speed_10m").and_then(Value::as_array);
    times
        .iter()
        .enumerate()
        .skip(start)
        .take(HOURLY_POINTS)
        .filter_map(|(index, time)| {
            let time = time.as_str()?.trim();
            if time.is_empty() {
                return None;
            }
            Some(WeatherHourlyPoint {
                time: time.to_string(),
                temperature: array_number(temperatures, index),
                condition: codes
                    .and_then(|values| values.get(index))
                    .and_then(Value::as_i64)
                    .map(weather_code_label)
                    .unwrap_or_else(|| "Condition unavailable".to_string()),
                precipitation_probability: array_number(rain, index),
                wind_speed: array_number(wind, index),
            })
        })
        .collect()
}

fn number(object: &serde_json::Map<String, Value>, key: &str) -> Option<f64> {
    object
        .get(key)
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite())
}

fn first_number(value: Option<&Value>) -> Option<f64> {
    value
        .and_then(Value::as_array)
        .and_then(|values| values.first())
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite())
}

fn first_string(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_array)
        .and_then(|values| values.first())
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn local_time(value: &str) -> &str {
    let time = value.rsplit_once('T').map_or(value, |(_, time)| time);
    time.get(..5).unwrap_or(time)
}

fn parse_iso_date(value: &str) -> Option<(i32, u32, u32)> {
    let mut parts = value.split('-');
    let year = parts.next()?.parse().ok()?;
    let month = parts.next()?.parse().ok()?;
    let day = parts.next()?.get(..2)?.parse().ok()?;
    (1..=12).contains(&month).then_some(())?;
    (1..=31).contains(&day).then_some(())?;
    Some((year, month, day))
}

fn weekday_index(year: i32, month: u32, day: u32) -> usize {
    // Gregorian weekday calculation with Monday as index zero.
    let month = i64::from(month);
    let year = i64::from(year) - i64::from(month <= 2);
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let adjusted_month = month + if month > 2 { -3 } else { 9 };
    let day_of_year = (153 * adjusted_month + 2) / 5 + i64::from(day) - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    (era * 146_097 + day_of_era + 2).rem_euclid(7) as usize
}

fn weather_symbol(condition: &str) -> &'static str {
    match condition {
        "Clear sky" | "Mainly clear" => "☀",
        "Partly cloudy" => "⛅",
        "Fog" => "≋",
        "Drizzle" | "Rain" | "Rain showers" => "☂",
        "Freezing drizzle" | "Freezing rain" | "Snow" | "Snow showers" => "❄",
        "Thunderstorm" | "Hailstorm" => "ϟ",
        _ => "☁",
    }
}

fn weather_glyph_key(condition: &str) -> &'static str {
    match condition {
        "Clear sky" | "Mainly clear" => "clear",
        "Partly cloudy" => "partly-cloudy",
        "Overcast" => "cloud",
        "Fog" => "fog",
        "Drizzle" => "drizzle",
        "Freezing drizzle" => "freezing-drizzle",
        "Rain" => "rain",
        "Freezing rain" => "freezing-rain",
        "Rain showers" => "rain-showers",
        "Snow" => "snow",
        "Snow showers" => "snow-showers",
        "Thunderstorm" => "thunderstorm",
        "Hailstorm" => "hailstorm",
        _ => "cloud",
    }
}

fn array_number(values: Option<&Vec<Value>>, index: usize) -> Option<f64> {
    values
        .and_then(|values| values.get(index))
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite())
}

fn format_temperature(value: f64, units: WeatherUnits) -> String {
    let suffix = match units {
        WeatherUnits::Metric => "°C",
        WeatherUnits::Imperial => "°F",
    };
    format!("{value:.0}{suffix}")
}

fn format_wind(value: f64, units: WeatherUnits) -> String {
    let suffix = match units {
        WeatherUnits::Metric => "km/h",
        WeatherUnits::Imperial => "mph",
    };
    format!("{value:.0} {suffix}")
}

fn weather_code_label(code: i64) -> String {
    match code {
        0 => "Clear sky",
        1 => "Mainly clear",
        2 => "Partly cloudy",
        3 => "Overcast",
        45 | 48 => "Fog",
        51..=55 => "Drizzle",
        56 | 57 => "Freezing drizzle",
        61..=65 => "Rain",
        66 | 67 => "Freezing rain",
        71..=77 => "Snow",
        80..=82 => "Rain showers",
        85 | 86 => "Snow showers",
        95 => "Thunderstorm",
        96 | 99 => "Hailstorm",
        _ => "Unknown conditions",
    }
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::{
        REFRESH_INTERVAL_MS, WeatherCache, WeatherLocation, WeatherSnapshot, WeatherStatus,
        WeatherUnits, load_cache, load_cached, location_input, parse_geocoding_payload,
        parse_location_input, parse_payload, save_cache_atomic, save_location,
    };
    use serde_json::json;
    use std::{fs, path::PathBuf};

    fn payload() -> serde_json::Value {
        json!({
            "current": {
                "time": "2026-11-16T17:30",
                "temperature_2m": 12.4,
                "relative_humidity_2m": 71,
                "apparent_temperature": 11.1,
                "weather_code": 2,
                "wind_speed_10m": 14.0,
                "wind_direction_10m": 225,
                "precipitation": 0.1,
                "pressure_msl": 1014.0,
                "cloud_cover": 72
            },
            "timezone": "Europe/Bucharest",
            "hourly": {
                "time": ["2026-11-16T18:00", "2026-11-16T19:00", "2026-11-16T20:00"],
                "temperature_2m": [12.0, 11.5, 10.8],
                "weather_code": [2, 61, 3],
                "precipitation_probability": [20, 80, 10],
                "wind_speed_10m": [14.0, 18.0, 12.0]
            },
            "daily": {
                "time": ["2026-11-16", "2026-11-17", "2026-11-18"],
                "weather_code": [2, 61, 0],
                "temperature_2m_max": [15.8, 11.0, 14.5],
                "temperature_2m_min": [7.4, 4.2, 5.0],
                "uv_index_max": [2.3, 3.0, 3.4],
                "precipitation_probability_max": [20, 80, 5],
                "wind_speed_10m_max": [14.0, 22.0, 10.0],
                "sunrise": ["2026-11-16T07:30", "2026-11-17T07:31", "2026-11-18T07:32"],
                "sunset": ["2026-11-16T16:49", "2026-11-17T16:48", "2026-11-18T16:47"]
            }
        })
    }

    #[test]
    fn context_available_is_false_only_for_unconfigured_snapshots() {
        let location = WeatherLocation::new(44.43, 26.10, "Bucharest");
        let snapshot = parse_payload(&payload(), &location, 1_000, 121_000, 600_000).unwrap();
        assert!(snapshot.context_available());

        let mut stale = snapshot.clone();
        stale.status = WeatherStatus::Stale;
        assert!(stale.context_available());

        let mut offline = snapshot.clone();
        offline.status = WeatherStatus::Offline;
        assert!(offline.context_available());

        let mut malformed = snapshot.clone();
        malformed.status = WeatherStatus::Malformed;
        assert!(malformed.context_available());

        let unconfigured = WeatherSnapshot::unconfigured();
        assert!(!unconfigured.context_available());
    }

    #[test]
    fn parses_current_and_daily_values_with_freshness() {
        let location = WeatherLocation::new(44.43, 26.10, "Bucharest");
        let snapshot = parse_payload(&payload(), &location, 1_000, 121_000, 600_000).unwrap();
        assert_eq!(snapshot.status, WeatherStatus::Fresh);
        assert_eq!(snapshot.location, "Bucharest");
        assert_eq!(snapshot.timezone, "Europe/Bucharest");
        assert_eq!(snapshot.condition, "Partly cloudy");
        assert_eq!(snapshot.temperature_label(WeatherUnits::Metric), "12°C");
        assert_eq!(
            snapshot.range_label(WeatherUnits::Metric),
            "High 16°C · Low 7°C"
        );
        assert_eq!(snapshot.forecast.len(), 3);
        assert_eq!(
            snapshot.forecast_rows()[1],
            "2026-11-17 · Rain · 11°C / 4°C · rain 80% · wind 22 km/h"
        );
        assert_eq!(snapshot.compact_forecast_rows()[1], "11-17  ☂\n11°C / 4°C");
        assert_eq!(snapshot.hourly.len(), 3);
        assert_eq!(
            snapshot.hourly_rows()[1],
            "19:00 · Rain · 12°C · rain 80% · wind 18 km/h"
        );
        assert_eq!(snapshot.peak_rain_label(), "Peak rain · 80% at 19:00");
        assert_eq!(snapshot.age_minutes, Some(2));
    }

    #[test]
    fn stale_and_malformed_payloads_remain_explicit() {
        let location = WeatherLocation::new(44.43, 26.10, "Bucharest");
        let stale = parse_payload(&payload(), &location, 1_000, 700_001, 600_000).unwrap();
        assert_eq!(stale.status, WeatherStatus::Stale);
        assert!(parse_payload(&json!({}), &location, 1, 1, 600_000).is_err());
    }

    #[test]
    fn cache_round_trip_is_atomic_and_readable() {
        let root = std::env::temp_dir().join(format!("darkboard-weather-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let path = root.join("weather.json");
        let cache = WeatherCache::new(WeatherLocation::new(1.0, 2.0, "Test"), 10, payload());
        save_cache_atomic(&path, &cache).unwrap();
        let loaded: WeatherCache =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(loaded.location.name, "Test");
        assert_eq!(loaded.payload, payload());
        let entries: Vec<PathBuf> = fs::read_dir(&root)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(entries, vec![path]);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cache_keeps_its_age_through_rename_and_discards_different_units() {
        let path = std::env::temp_dir().join(format!(
            "darkboard-weather-cache-units-{}.json",
            std::process::id()
        ));
        let _ = fs::remove_file(&path);
        let mut location = WeatherLocation::new(1.0, 2.0, "Original");
        location.timezone = "Europe/Bucharest".into(); // Legacy cache stored the resolved zone.
        let cache = WeatherCache::new(location.clone(), 1_000, payload());
        save_cache_atomic(&path, &cache).unwrap();

        location.name = "Renamed".into();
        location.timezone = "auto".into();
        save_location(&path, &location).unwrap();
        let mut snapshot = load_cached(&path, 121_000, REFRESH_INTERVAL_MS);
        assert_eq!(snapshot.location, "Renamed");
        assert_eq!(snapshot.status, WeatherStatus::Fresh);
        assert_eq!(snapshot.age_minutes, Some(2));
        snapshot.update_age(601_000, REFRESH_INTERVAL_MS);
        assert_eq!(snapshot.status, WeatherStatus::Stale);
        assert_eq!(snapshot.age_minutes, Some(10));

        location.units = WeatherUnits::Imperial;
        save_location(&path, &location).unwrap();
        let cache = load_cache(&path).unwrap();
        assert_eq!(cache.location, location);
        assert_eq!(cache.fetched_at_ms, 0);
        assert!(cache.payload.is_null());
        fs::remove_file(path).unwrap();
    }

    #[cfg(feature = "weather-live")]
    #[test]
    fn offline_fallback_keeps_only_matching_payload_with_its_age() {
        let path = std::env::temp_dir().join(format!(
            "darkboard-weather-offline-units-{}.json",
            std::process::id()
        ));
        let mut location = WeatherLocation::new(1.0, 2.0, "Saved");
        location.country = "Romania".into();
        let mut payload = payload();
        payload["current_units"] = json!({"temperature_2m": "°C", "wind_speed_10m": "km/h"});
        let cache = WeatherCache::new(location.clone(), 1_000, payload.clone());
        save_cache_atomic(&path, &cache).unwrap();

        let mut offline = super::load_offline(&path, &location, 121_000);
        assert_eq!(offline.status, WeatherStatus::Stale);
        assert_eq!(offline.location, "Saved, Romania");
        assert_eq!(offline.age_minutes, Some(2));
        assert_eq!(offline.temperature_label(offline.units), "12°C");
        offline.update_age(181_000, REFRESH_INTERVAL_MS);
        assert_eq!(offline.status, WeatherStatus::Stale);
        assert_eq!(offline.age_minutes, Some(3));

        location.units = WeatherUnits::Imperial;
        let offline = super::load_offline(&path, &location, 121_000);
        assert_eq!(offline.status, WeatherStatus::Offline);
        assert_eq!(offline.location, "Saved, Romania");
        assert_eq!(offline.units, WeatherUnits::Imperial);
        assert_eq!(offline.age_minutes, None);
        assert_eq!(offline.temperature, None);
        // Older builds could change the metadata while leaving the old numbers.
        let mislabeled_cache = WeatherCache::new(location.clone(), 1_000, payload);
        save_cache_atomic(&path, &mislabeled_cache).unwrap();
        assert_eq!(
            super::load_offline(&path, &location, 121_000).status,
            WeatherStatus::Offline
        );
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn location_input_is_strict_and_round_trips() {
        let location = parse_location_input("44.4268, 26.1025, Bucharest").unwrap();
        assert_eq!(location.name, "Bucharest");
        assert_eq!(location_input(&location), "44.4268, 26.1025, Bucharest");
        assert!(parse_location_input("91, 0, Invalid").is_err());
        assert!(parse_location_input("44, 181, Invalid").is_err());
        assert!(parse_location_input("not-a-coordinate").is_err());
    }

    #[test]
    fn units_parse_is_explicit_and_safe() {
        assert_eq!(WeatherUnits::parse("imperial"), WeatherUnits::Imperial);
        assert_eq!(WeatherUnits::parse("unexpected"), WeatherUnits::Metric);
        assert_eq!(WeatherUnits::Imperial.label(), "Imperial");
        assert_eq!(
            WeatherSnapshot::offline_with_units("Saved", WeatherUnits::Imperial).units,
            WeatherUnits::Imperial
        );
    }

    #[test]
    fn timezone_values_are_normalized_without_accepting_query_text() {
        assert_eq!(
            super::normalize_timezone("Europe/Bucharest"),
            "Europe/Bucharest"
        );
        assert_eq!(super::normalize_timezone(" auto "), "auto");
        assert_eq!(super::normalize_timezone("Europe/Bucharest&x=1"), "auto");
    }

    #[test]
    fn geocoding_parser_is_bounded_and_preserves_timezone() {
        let payload = json!({
            "results": [
                {
                    "name": "Bucharest",
                    "country": "Romania",
                    "admin1": "Bucharest",
                    "latitude": 44.4268,
                    "longitude": 26.1025,
                    "timezone": "Europe/Bucharest"
                },
                {
                    "name": "Invalid",
                    "latitude": 100.0,
                    "longitude": 0.0
                },
                {
                    "name": "Bucharest",
                    "country": "Romania",
                    "latitude": 44.4268,
                    "longitude": 26.1025
                }
            ]
        });
        let candidates = parse_geocoding_payload(&payload).unwrap();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].timezone, "Europe/Bucharest");
        assert_eq!(candidates[0].input(), "44.4268, 26.1025, Bucharest");
        assert!(candidates[0].label().contains("Romania"));
        assert!(parse_geocoding_payload(&json!({ "results": [] })).is_err());
    }
}
