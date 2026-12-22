use crate::{metrics, usage};
use anyhow::{Context as _, Result, anyhow};
use chrono::{Datelike, NaiveDate, Weekday};
use serde::Deserialize;
use serenity::all::{CreateAttachment, CreateEmbed, CreateEmbedFooter};
use std::{env, sync::LazyLock, time::Duration};
use tracing::{debug, info, warn};

const OPEN_METEO_BASE: &str = "https://api.open-meteo.com/v1/forecast";
const OPENCAGE_BASE: &str = "https://api.opencagedata.com/geocode/v1/json";
const EMBED_COLOR: u32 = 0x0099ff;

static HTTP: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .user_agent(concat!("ClimaBot/", env!("CARGO_PKG_VERSION")))
        .build()
        .expect("failed to build HTTP client")
});

/// Error returned when geocoding finds nothing for the query, so the command
/// can tell the user instead of reporting a generic failure.
#[derive(Debug)]
pub struct LocationNotFound(pub String);

impl std::fmt::Display for LocationNotFound {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "location not found: {}", self.0)
    }
}

impl std::error::Error for LocationNotFound {}

/// OpenCage's free-tier daily quota is spent — a hard cap that resets at
/// 00:00 UTC. Not a bot failure: the command explains it to the user.
#[derive(Debug)]
pub struct QuotaExhausted(pub Option<chrono::DateTime<chrono::Utc>>);

impl std::fmt::Display for QuotaExhausted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            Some(at) => write!(f, "the geocoding quota is spent until {} UTC", at.format("%H:%M")),
            None => write!(f, "the geocoding quota is spent"),
        }
    }
}

impl std::error::Error for QuotaExhausted {}

// ─────────────────────────────────────────────
//  OpenCage geocoding response
// ─────────────────────────────────────────────

#[derive(Debug, Deserialize, Default)]
struct GeocodingResponse {
    #[serde(default)]
    results: Vec<GeocodingResult>,
    /// Free-tier quota, reported in every response.
    #[serde(default)]
    rate: Option<GeocodingRate>,
}

#[derive(Debug, Deserialize)]
struct GeocodingRate {
    limit: u64,
    remaining: u64,
    /// Unix time of the next reset.
    reset: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct GeocodingResult {
    formatted: String,
    geometry: Geometry,
}

#[derive(Debug, Deserialize)]
struct Geometry {
    lat: f64,
    lng: f64,
}

// ─────────────────────────────────────────────
//  Open-Meteo current weather response
// ─────────────────────────────────────────────

#[derive(Debug, Deserialize)]
struct WeatherResponse {
    current: CurrentWeather,
    utc_offset_seconds: i32,
    hourly: Option<OutlookHourly>,
}

/// The hours the precipitation map covers, at the location itself.
#[derive(Debug, Deserialize)]
struct OutlookHourly {
    #[serde(default)]
    precipitation_probability: Vec<Option<f64>>,
    #[serde(default)]
    precipitation: Vec<Option<f64>>,
}

/// Rain at the location over the hours the precipitation map covers (now to
/// +3 h): decides whether the map's grid of forecasts is worth fetching.
#[derive(Debug, Default, Clone, Copy)]
pub struct RainOutlook {
    /// Highest hourly chance of precipitation, in %; `None` if the model has none.
    pub max_chance: Option<f64>,
    /// Total precipitation forecast, in mm.
    pub total_mm: f64,
}

#[derive(Debug, Deserialize)]
pub struct CurrentWeather {
    pub temperature_2m: f64,
    pub apparent_temperature: f64,
    pub relativehumidity_2m: f64,
    pub weathercode: i32,
    pub pressure_msl: f64,
    pub cloudcover: f64,
    pub windspeed_10m: f64,
    pub winddirection_10m: f64,
    /// Offset of the location's time zone (top level of the response).
    #[serde(skip)]
    pub utc_offset_seconds: i32,
    #[serde(skip)]
    pub rain_outlook: RainOutlook,
}

// ─────────────────────────────────────────────
//  Open-Meteo 5-day forecast response
// ─────────────────────────────────────────────

#[derive(Debug, Deserialize)]
struct ForecastResponse {
    daily: ForecastDaily,
}

#[derive(Debug, Deserialize)]
pub struct ForecastDaily {
    pub time: Vec<String>,
    pub temperature_2m_max: Vec<Option<f64>>,
    pub temperature_2m_min: Vec<Option<f64>>,
    pub precipitation_probability_max: Vec<Option<f64>>,
}

// ─────────────────────────────────────────────
//  API calls
// ─────────────────────────────────────────────

pub struct Location {
    pub lat: f64,
    pub lng: f64,
    pub formatted: String,
}

/// Resolve a free-text location string into lat/lng via OpenCage.
pub async fn get_coordinates(location: &str) -> Result<Location> {
    let api_key = env::var("OPENCAGEAPIKEY").map_err(|_| anyhow!("OPENCAGEAPIKEY env var not set"))?;
    let api_key = api_key.trim();

    debug!(location, "Geocoding location");

    let result = HTTP
        .get(OPENCAGE_BASE)
        .query(&[("key", api_key), ("q", location), ("no_annotations", "1"), ("limit", "1")])
        .send()
        .await;
    let response: GeocodingResponse = match result {
        Ok(r) if r.status() == reqwest::StatusCode::PAYMENT_REQUIRED => {
            // The free tier hard-caps the daily quota; the body carries the
            // provider's own view of it, including the reset time.
            let quota: GeocodingResponse = r.json().await.unwrap_or_default();
            let reset = quota.rate.as_ref().and_then(|r| r.reset).and_then(|t| chrono::DateTime::from_timestamp(t, 0));
            metrics::WEATHER_API_COUNTER.with_label_values(&["geocoding", "quota"]).inc();
            usage::record(usage::Service::OpenCage, 1, false);
            if let Some(r) = &quota.rate {
                usage::report(usage::Service::OpenCage, r.limit, r.remaining, reset);
            }
            return Err(anyhow::Error::new(QuotaExhausted(reset)));
        }
        Ok(r) => match r.error_for_status() {
            Ok(r) => r.json().await.context("invalid OpenCage response")?,
            Err(e) => {
                metrics::WEATHER_API_COUNTER.with_label_values(&["geocoding", "error"]).inc();
                usage::record(usage::Service::OpenCage, 1, false);
                return Err(anyhow!(e).context("OpenCage request failed"));
            }
        },
        Err(e) => {
            metrics::WEATHER_API_COUNTER.with_label_values(&["geocoding", "error"]).inc();
            usage::record(usage::Service::OpenCage, 1, false);
            return Err(anyhow!(e).context("OpenCage request failed"));
        }
    };
    metrics::WEATHER_API_COUNTER.with_label_values(&["geocoding", "success"]).inc();
    usage::record(usage::Service::OpenCage, 1, true);
    if let Some(r) = &response.rate {
        let reset = r.reset.and_then(|t| chrono::DateTime::from_timestamp(t, 0));
        usage::report(usage::Service::OpenCage, r.limit, r.remaining, reset);
    }

    let result = response.results.into_iter().next().ok_or_else(|| LocationNotFound(location.to_string()))?;

    info!(location, resolved = %result.formatted, "Resolved coordinates");

    Ok(Location { lat: result.geometry.lat, lng: result.geometry.lng, formatted: result.formatted })
}

/// Longest pause before retrying a rate-limited Open-Meteo request.
const MAX_429_WAIT: u64 = 30;

/// Send an Open-Meteo request, retrying once when it is rate-limited (429),
/// honouring the `Retry-After` the API sends with it.
pub(crate) async fn send_open_meteo(
    build: impl Fn() -> reqwest::RequestBuilder,
) -> Result<reqwest::Response, reqwest::Error> {
    let mut response = build().send().await?;
    if response.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
        let wait = response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(2)
            .clamp(1, MAX_429_WAIT);
        debug!(wait_secs = wait, "Open-Meteo rate-limited; retrying once");
        tokio::time::sleep(Duration::from_secs(wait)).await;
        response = build().send().await?;
    }
    Ok(response)
}

async fn open_meteo<T: serde::de::DeserializeOwned>(kind: &str, params: &[(&str, String)]) -> Result<T> {
    let result = async {
        let r = send_open_meteo(|| HTTP.get(OPEN_METEO_BASE).query(params)).await?.error_for_status()?;
        r.json::<T>().await
    }
    .await;

    let status = if result.is_ok() { "success" } else { "error" };
    metrics::WEATHER_API_COUNTER.with_label_values(&[kind, status]).inc();
    usage::record(usage::Service::OpenMeteo, 1, result.is_ok());
    result.with_context(|| format!("Open-Meteo {kind} request failed"))
}

/// Fetch current conditions for a coordinate.
pub async fn get_current(loc: &Location) -> Result<CurrentWeather> {
    let params = [
        ("latitude", loc.lat.to_string()),
        ("longitude", loc.lng.to_string()),
        (
            "current",
            "temperature_2m,apparent_temperature,relativehumidity_2m,weathercode,\
             pressure_msl,cloudcover,windspeed_10m,winddirection_10m"
                .to_string(),
        ),
        // From the current hour to the end of the map's last forecast hour.
        ("hourly", "precipitation_probability,precipitation".to_string()),
        ("forecast_hours", "5".to_string()),
        ("timezone", "auto".to_string()),
    ];
    let response: WeatherResponse = open_meteo("current", &params).await?;
    let rain_outlook = response
        .hourly
        .map(|h| RainOutlook {
            max_chance: h.precipitation_probability.iter().flatten().copied().reduce(f64::max),
            total_mm: h.precipitation.iter().flatten().sum(),
        })
        .unwrap_or_default();
    Ok(CurrentWeather { utc_offset_seconds: response.utc_offset_seconds, rain_outlook, ..response.current })
}

/// Fetch a 5-day daily forecast for a coordinate.
pub async fn get_forecast(loc: &Location) -> Result<ForecastDaily> {
    let params = [
        ("latitude", loc.lat.to_string()),
        ("longitude", loc.lng.to_string()),
        ("daily", "temperature_2m_max,temperature_2m_min,precipitation_probability_max".to_string()),
        ("forecast_days", "5".to_string()),
        ("timezone", "auto".to_string()),
    ];
    let response: ForecastResponse = open_meteo("forecast", &params).await?;
    Ok(response.daily)
}

// ─────────────────────────────────────────────
//  Units
// ─────────────────────────────────────────────

/// Units the results are shown in. Open-Meteo always answers in metric;
/// imperial values are converted here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Units {
    #[default]
    Metric,
    Imperial,
}

impl Units {
    /// Parse the `units` command option; anything but `imperial` is metric.
    pub fn from_option(value: Option<&str>) -> Self {
        match value {
            Some("imperial") => Units::Imperial,
            _ => Units::Metric,
        }
    }

    fn temperature(self, celsius: f64) -> String {
        match self {
            Units::Metric => format!("{celsius:.1}°C"),
            Units::Imperial => format!("{:.1}°F", celsius * 9.0 / 5.0 + 32.0),
        }
    }

    fn speed(self, kmh: f64) -> String {
        match self {
            Units::Metric => format!("{kmh:.1} km/h"),
            Units::Imperial => format!("{:.1} mph", kmh / 1.609_344),
        }
    }

    fn pressure(self, hpa: f64) -> String {
        match self {
            Units::Metric => format!("{hpa:.0} hPa"),
            Units::Imperial => format!("{:.2} inHg", hpa / 33.863_886),
        }
    }
}

// ─────────────────────────────────────────────
//  Discord message builders
// ─────────────────────────────────────────────

/// Build the `/weather` embed and its attachments: the weather icon and, when
/// available, the animated precipitation map.
pub fn weather_embed(
    loc: &Location,
    c: &CurrentWeather,
    units: Units,
    radar: Option<super::radar::Map>,
) -> (CreateEmbed, Vec<CreateAttachment>) {
    if c.temperature_2m == 0.0 && c.weathercode == 0 {
        warn!(location = %loc.formatted, "Suspicious weather data");
    }

    let mut attachments = vec![CreateAttachment::bytes(weather_image(c.weathercode), "weather.png")];

    let mut embed = CreateEmbed::new()
        .title(format!("{} Weather in {}", weather_emoji(c.weathercode), loc.formatted))
        .description(format!("**{}**", weather_description(c.weathercode)))
        .field(
            "\u{200b}",
            format!(
                "🌡 **Temperature:** {}\n\
                 🌡️ **Feels Like:** {}\n\
                 💧 **Humidity:** {:.0}%\n\
                 ☁ **Clouds:** {:.0}%",
                units.temperature(c.temperature_2m),
                units.temperature(c.apparent_temperature),
                c.relativehumidity_2m,
                c.cloudcover,
            ),
            true,
        )
        .field(
            "\u{200b}",
            format!(
                "🌬 **Wind:** {}\n\
                 🧭 **Direction:** {:.0}° {}\n\
                 📊 **Pressure:** {}",
                units.speed(c.windspeed_10m),
                c.winddirection_10m,
                compass_point(c.winddirection_10m),
                units.pressure(c.pressure_msl),
            ),
            true,
        )
        .color(EMBED_COLOR)
        .thumbnail("attachment://weather.png")
        .footer(CreateEmbedFooter::new("Open-Meteo · OpenCage"));

    if let Some(map) = radar {
        attachments.push(CreateAttachment::bytes(map.gif, "precipitation.gif"));
        let caption = if map.precipitation_expected {
            "🗺 **Precipitation:** now and the next 3 hours (forecast model) · ⚡ thunderstorm"
        } else {
            "🗺 **Precipitation:** none expected here in the next 3 hours"
        };
        embed = embed
            .field("\u{200b}", caption, false)
            .image("attachment://precipitation.gif")
            .footer(CreateEmbedFooter::new(format!("Open-Meteo · OpenCage · Map {}", super::radar::ATTRIBUTION)));
    }

    (embed, attachments)
}

/// Build the `/weather forecast` embed.
pub fn forecast_embed(loc: &Location, d: &ForecastDaily, units: Units) -> CreateEmbed {
    let mut embed = CreateEmbed::new().title(format!("🌦 5-day forecast for {}", loc.formatted)).color(EMBED_COLOR);

    let fmt_temp = |v: Option<&Option<f64>>| match v.copied().flatten() {
        Some(t) => units.temperature(t),
        None => "–".into(),
    };

    for (i, day) in d.time.iter().enumerate() {
        let rain = match d.precipitation_probability_max.get(i).copied().flatten() {
            Some(p) => format!("{p:.0}%"),
            None => "–".into(),
        };
        embed = embed.field(
            format!("📅 {}", format_date(day)),
            format!(
                "⬆ {} ⬇ {}\n💧 Chance of rain: {rain}",
                fmt_temp(d.temperature_2m_max.get(i)),
                fmt_temp(d.temperature_2m_min.get(i)),
            ),
            true,
        );
    }

    embed
}

/// Format an ISO date like `2026-09-29` as `Tue, 29/09`: English weekday,
/// day before month.
fn format_date(iso: &str) -> String {
    let Ok(date) = NaiveDate::parse_from_str(iso, "%Y-%m-%d") else {
        return iso.to_string();
    };
    let weekday = match date.weekday() {
        Weekday::Mon => "Mon",
        Weekday::Tue => "Tue",
        Weekday::Wed => "Wed",
        Weekday::Thu => "Thu",
        Weekday::Fri => "Fri",
        Weekday::Sat => "Sat",
        Weekday::Sun => "Sun",
    };
    format!("{weekday}, {}", date.format("%d/%m"))
}

fn compass_point(degrees: f64) -> &'static str {
    const POINTS: [&str; 8] = ["N", "NE", "E", "SE", "S", "SW", "W", "NW"];
    let idx = ((degrees.rem_euclid(360.0) + 22.5) / 45.0) as usize % 8;
    POINTS[idx]
}

// ─────────────────────────────────────────────
//  WMO weather code helpers
//  https://open-meteo.com/en/docs#weathervariables
// ─────────────────────────────────────────────

pub fn weather_description(code: i32) -> &'static str {
    match code {
        0 => "Clear sky",
        1 => "Mainly clear",
        2 => "Partly cloudy",
        3 => "Overcast",
        45 => "Fog",
        48 => "Depositing rime fog",
        51 => "Light drizzle",
        53 => "Moderate drizzle",
        55 => "Dense drizzle",
        56 => "Light freezing drizzle",
        57 => "Dense freezing drizzle",
        61 => "Slight rain",
        63 => "Moderate rain",
        65 => "Heavy rain",
        66 => "Light freezing rain",
        67 => "Heavy freezing rain",
        71 => "Slight snowfall",
        73 => "Moderate snowfall",
        75 => "Heavy snowfall",
        77 => "Snow grains",
        80 => "Slight rain showers",
        81 => "Moderate rain showers",
        82 => "Violent rain showers",
        85 => "Slight snow showers",
        86 => "Heavy snow showers",
        95 => "Thunderstorm",
        96 => "Thunderstorm with slight hail",
        99 => "Thunderstorm with heavy hail",
        _ => "Unknown",
    }
}

fn weather_emoji(code: i32) -> &'static str {
    match code {
        0 => "☀️",
        1 | 2 => "⛅",
        3 => "☁️",
        45 | 48 => "🌫️",
        51..=57 => "🌦️",
        61..=67 | 80..=82 => "🌧️",
        71..=77 | 85 | 86 => "🌨️",
        95..=99 => "⛈️",
        _ => "🌡️",
    }
}

/// Weather icon PNG, embedded in the binary so the image needs no asset files.
fn weather_image(code: i32) -> &'static [u8] {
    macro_rules! icon {
        ($name:literal) => {
            include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/images/icons8-", $name, "-48.png"))
        };
    }
    // Clippy sees the `include_bytes!` arms as identical; they load different files.
    #[allow(clippy::match_same_arms)]
    match code {
        0 => icon!("sun"),
        1 | 2 => icon!("partly-cloudy-day"),
        3 => icon!("cloud"),
        45 => icon!("fog"),
        48 => icon!("haze"),
        51 | 61 | 80 => icon!("light-rain"),
        53 | 63 | 81 => icon!("moderate-rain"),
        55 => icon!("rain"),
        65 => icon!("heavy-rain"),
        82 => icon!("torrential-rain"),
        56 | 57 | 66 | 67 => icon!("sleet"),
        71 | 85 => icon!("light-snow"),
        73 | 77 => icon!("snow"),
        75 | 86 => icon!("snow-storm"),
        95 => icon!("storm"),
        96 | 99 => icon!("hail"),
        _ => icon!("puzzled"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates() {
        assert_eq!(format_date("2026-09-29"), "Tue, 29/09");
        assert_eq!(format_date("2026-10-04"), "Sun, 04/10");
        assert_eq!(format_date("garbage"), "garbage");
    }

    #[test]
    fn units() {
        assert_eq!(Units::from_option(None), Units::Metric);
        assert_eq!(Units::from_option(Some("metric")), Units::Metric);
        assert_eq!(Units::from_option(Some("imperial")), Units::Imperial);

        assert_eq!(Units::Metric.temperature(21.5), "21.5°C");
        assert_eq!(Units::Imperial.temperature(0.0), "32.0°F");
        assert_eq!(Units::Imperial.temperature(-40.0), "-40.0°F");
        assert_eq!(Units::Metric.speed(16.1), "16.1 km/h");
        assert_eq!(Units::Imperial.speed(16.09344), "10.0 mph");
        assert_eq!(Units::Metric.pressure(1013.25), "1013 hPa");
        assert_eq!(Units::Imperial.pressure(1013.25), "29.92 inHg");
    }

    #[test]
    fn compass() {
        assert_eq!(compass_point(0.0), "N");
        assert_eq!(compass_point(359.0), "N");
        assert_eq!(compass_point(90.0), "E");
        assert_eq!(compass_point(200.0), "S");
        assert_eq!(compass_point(300.0), "NW");
    }

    #[test]
    fn every_documented_code_has_description_and_icon() {
        let codes = [
            0, 1, 2, 3, 45, 48, 51, 53, 55, 56, 57, 61, 63, 65, 66, 67, 71, 73, 75, 77, 80, 81, 82, 85, 86, 95, 96, 99,
        ];
        let unknown = weather_image(-1);
        for code in codes {
            assert_ne!(weather_description(code), "Unknown", "code {code}");
            assert_ne!(weather_image(code).as_ptr(), unknown.as_ptr(), "code {code}");
        }
    }

    #[test]
    fn forecast_deserializes_nulls() {
        let json = r#"{"daily":{"time":["2026-09-29"],"temperature_2m_max":[null],
            "temperature_2m_min":[12.5],"precipitation_probability_max":[null]}}"#;
        let r: ForecastResponse = serde_json::from_str(json).unwrap();
        let loc = Location { lat: 0.0, lng: 0.0, formatted: "X".into() };
        let _ = forecast_embed(&loc, &r.daily, Units::Imperial);
        assert_eq!(r.daily.temperature_2m_min[0], Some(12.5));
    }

    #[test]
    fn quota_messages() {
        let at = chrono::DateTime::from_timestamp(1_797_810_000, 0).unwrap();
        assert!(format!("{}", QuotaExhausted(Some(at))).contains("UTC"));
        assert!(format!("{}", QuotaExhausted(None)).ends_with("spent"));
    }

    #[tokio::test]
    async fn retries_once_on_open_meteo_429() {
        use axum::http::{StatusCode, header};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU32, Ordering};

        let hits = Arc::new(AtomicU32::new(0));
        let app = {
            let hits = hits.clone();
            axum::Router::new().route(
                "/x",
                axum::routing::get(move || {
                    let hits = hits.clone();
                    async move {
                        let n = hits.fetch_add(1, Ordering::SeqCst);
                        if n == 0 {
                            (StatusCode::TOO_MANY_REQUESTS, [(header::RETRY_AFTER, "1")])
                        } else {
                            (StatusCode::OK, [(header::CONTENT_TYPE, "text/plain")])
                        }
                    }
                }),
            )
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let response = send_open_meteo(|| HTTP.get(format!("http://{addr}/x"))).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(hits.load(Ordering::SeqCst), 2, "the 429 was retried once");
    }
}
