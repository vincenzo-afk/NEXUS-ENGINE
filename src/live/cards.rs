//! Cards above the results: the weather, exchange rates, the time elsewhere
//! and what a word means.

use super::plain_text;
use crate::error::Result;
use serde_json::{json, Value};

/// What a query asks for, if a card can answer it.
#[derive(Debug, Clone, PartialEq)]
pub enum Request {
    Weather { place: String },
    Time { place: String },
    Currency { amount: f64, from: &'static str, to: &'static str },
    Definition { word: String },
}

/// Currencies with a published daily reference rate, and what people call
/// them. The first of those that share a name is meant by it.
const CURRENCIES: &[(&str, &[&str])] = &[
    ("USD", &["dollar", "dollars", "us dollar", "us dollars", "$"]),
    ("EUR", &["euro", "euros", "€"]),
    ("INR", &["rupee", "rupees", "indian rupee", "indian rupees", "rs", "₹"]),
    ("GBP", &["pound", "pounds", "british pound", "british pounds", "pound sterling", "£"]),
    ("JPY", &["yen", "japanese yen", "¥"]),
    ("CNY", &["yuan", "renminbi", "rmb", "chinese yuan"]),
    ("AUD", &["australian dollar", "australian dollars"]),
    ("CAD", &["canadian dollar", "canadian dollars"]),
    ("SGD", &["singapore dollar", "singapore dollars"]),
    ("NZD", &["new zealand dollar", "new zealand dollars"]),
    ("HKD", &["hong kong dollar", "hong kong dollars"]),
    ("CHF", &["swiss franc", "swiss francs", "franc", "francs"]),
    ("KRW", &["won", "korean won"]),
    ("THB", &["baht", "thai baht"]),
    ("MYR", &["ringgit", "malaysian ringgit"]),
    ("IDR", &["rupiah", "indonesian rupiah"]),
    ("PHP", &["philippine peso", "philippine pesos"]),
    ("MXN", &["mexican peso", "mexican pesos", "peso", "pesos"]),
    ("BRL", &["real", "reais", "brazilian real"]),
    ("ZAR", &["rand", "south african rand"]),
    ("SEK", &["swedish krona"]),
    ("NOK", &["norwegian krone"]),
    ("DKK", &["danish krone"]),
    ("PLN", &["zloty", "polish zloty"]),
    ("CZK", &["czech koruna"]),
    ("HUF", &["forint", "hungarian forint"]),
    ("RON", &["romanian leu"]),
    ("TRY", &["lira", "turkish lira"]),
    ("ILS", &["shekel", "shekels"]),
    ("ISK", &["icelandic krona"]),
];

/// Recognizes a query that a card answers. Needs no network, so every search
/// can be checked.
pub fn parse(query: &str) -> Option<Request> {
    let query = query.trim().trim_end_matches('?').to_lowercase();
    let query = query.split_whitespace().collect::<Vec<_>>().join(" ");
    let query = ["what is the ", "what's the ", "whats the ", "what is ", "show me the ", "show me ", "convert "]
        .iter()
        .find_map(|start| query.strip_prefix(start))
        .unwrap_or(&query);
    currency(query).or_else(|| weather(query)).or_else(|| time(query)).or_else(|| definition(query))
}

fn currency_code(name: &str) -> Option<&'static str> {
    let name = name.trim();
    CURRENCIES
        .iter()
        .find(|(code, names)| code.eq_ignore_ascii_case(name) || names.contains(&name))
        .map(|(code, _)| *code)
}

/// "100 usd to inr", "$5 in euros", "eur inr".
fn currency(query: &str) -> Option<Request> {
    let query = query.strip_suffix(" exchange rate").unwrap_or(query);
    let start = query.find(|c: char| c.is_ascii_digit());
    let (amount, rest) = match start {
        Some(at) => {
            // The sign can stand before the number.
            let end = query[at..].find(|c: char| !matches!(c, '0'..='9' | '.' | ',')).map_or(query.len(), |n| at + n);
            let amount: f64 = query[at..end].replace(',', "").parse().ok()?;
            (amount, format!("{} {}", &query[..at], &query[end..]))
        }
        None => (1.0, query.to_string()),
    };
    let rest = rest.trim();
    let pair = [" to ", " in ", " into ", " = "].iter().find_map(|by| rest.split_once(by));
    let (from, to) = pair.or_else(|| rest.split_once(' ').filter(|(from, to)| from.len() == 3 && to.len() == 3))?;
    let (from, to) = (currency_code(from)?, currency_code(to)?);
    (from != to && amount.is_finite() && amount > 0.0).then_some(Request::Currency { amount, from, to })
}

/// A place name out of what is left of a query, or `None` if it is not one.
fn place(text: &str) -> Option<String> {
    let mut words: Vec<&str> = text.split(' ').collect();
    while matches!(words.last(), Some(&("today" | "now" | "tomorrow" | "forecast" | "tonight" | "right" | "currently"))) {
        words.pop();
    }
    if matches!(words.first(), Some(&("in" | "at" | "for" | "current" | "today" | "today's"))) {
        words.remove(0);
    }
    let place = words.join(" ");
    let is_name = place.chars().all(|c| c.is_alphabetic() || matches!(c, ' ' | '-' | '\'' | '.' | ','));
    ((1..=4).contains(&words.len()) && place.len() >= 2 && is_name).then_some(place)
}

fn weather(query: &str) -> Option<Request> {
    // "weather channel" and the like are about something else.
    const OTHER: [&str; 22] = [
        "channel", "radar", "map", "app", "station", "stations", "balloon", "underground", "girl", "cold", "hot", "severe",
        "space", "news", "the", "vane", "bad", "extreme", "network", "report", "types", "api",
    ];
    let query = query.strip_prefix("current ").unwrap_or(query);
    let start = ["weather ", "temperature in ", "forecast for "].iter().find_map(|start| query.strip_prefix(start));
    let end = [" weather", " weather today", " weather forecast", " weather now", " weather tomorrow"];
    let place = place(start.or_else(|| end.iter().find_map(|end| query.strip_suffix(end)))?)?;
    (!place.split(' ').any(|word| OTHER.contains(&word))).then_some(Request::Weather { place })
}

fn time(query: &str) -> Option<Request> {
    let starts = ["time in ", "time now in ", "current time in ", "time is it in ", "what time is it in ", "local time in "];
    let place = place(starts.iter().find_map(|start| query.strip_prefix(start))?)?;
    Some(Request::Time { place })
}

fn definition(query: &str) -> Option<Request> {
    let start = ["define ", "definition of ", "meaning of ", "the meaning of "];
    let word = start.iter().find_map(|start| query.strip_prefix(start)).or_else(|| {
        let end = [" meaning", " definition", " meaning in english"];
        end.iter().find_map(|end| query.strip_suffix(end))
    });
    let word = word.or_else(|| query.strip_prefix("what does ")?.strip_suffix(" mean"))?;
    let word = word.trim_matches('"');
    let is_word = word.chars().all(|c| c.is_alphabetic() || matches!(c, ' ' | '-' | '\''));
    (is_word && !word.is_empty() && word.split(' ').count() <= 3).then(|| Request::Definition { word: word.to_string() })
}

/// Looks up the answer. `get` fetches JSON, `Null` standing for "not found".
pub fn answer(request: &Request, get: impl Fn(&str) -> Result<Value>) -> Result<Option<Value>> {
    match request {
        Request::Currency { amount, from, to } => {
            let reply = get(&format!("https://api.frankfurter.dev/v1/latest?base={from}&symbols={to}"))?;
            Ok(reply["rates"][to].as_f64().map(|rate| {
                json!({ "kind": "currency", "amount": amount, "from": from, "to": to, "rate": rate,
                        "result": amount * rate, "date": reply["date"],
                        "source": { "name": "Frankfurter, reference rates of central banks", "url": "https://frankfurter.dev/" } })
            }))
        }
        Request::Weather { place } => {
            let Some(place) = find_place(place, &get)? else { return Ok(None) };
            let reply = get(&format!(
                "https://api.open-meteo.com/v1/forecast?latitude={}&longitude={}&timezone=auto&forecast_days=6\
                 &current=temperature_2m,apparent_temperature,relative_humidity_2m,wind_speed_10m,weather_code\
                 &daily=weather_code,temperature_2m_max,temperature_2m_min,precipitation_probability_max",
                place["latitude"], place["longitude"]
            ))?;
            let (now, daily) = (&reply["current"], &reply["daily"]);
            if !now["temperature_2m"].is_number() {
                return Ok(None);
            }
            let days: Vec<Value> = daily["time"]
                .as_array()
                .into_iter()
                .flatten()
                .enumerate()
                .map(|(i, date)| {
                    json!({ "date": date, "sky": sky(&daily["weather_code"][i]),
                            "high": daily["temperature_2m_max"][i], "low": daily["temperature_2m_min"][i],
                            "rain": daily["precipitation_probability_max"][i] })
                })
                .collect();
            Ok(Some(json!({
                "kind": "weather", "place": place_name(&place), "sky": sky(&now["weather_code"]),
                "temperature": now["temperature_2m"], "feels_like": now["apparent_temperature"],
                "humidity": now["relative_humidity_2m"], "wind": now["wind_speed_10m"], "days": days,
                "source": { "name": "Open-Meteo.com", "url": "https://open-meteo.com/" },
            })))
        }
        Request::Time { place } => {
            let Some(place) = find_place(place, &get)? else { return Ok(None) };
            // The offset, unlike the time itself, can be kept for a while.
            let reply = get(&format!(
                "https://api.open-meteo.com/v1/forecast?latitude={}&longitude={}&timezone=auto&current=is_day",
                place["latitude"], place["longitude"]
            ))?;
            Ok(reply["utc_offset_seconds"].as_i64().map(|offset| {
                json!({ "kind": "time", "place": place_name(&place), "utc_offset_seconds": offset,
                        "zone": reply["timezone"], "source": { "name": "Open-Meteo.com", "url": "https://open-meteo.com/" } })
            }))
        }
        Request::Definition { word } => {
            let title = urlencoding::encode(&word.replace(' ', "_")).into_owned();
            let reply = get(&format!("https://en.wiktionary.org/api/rest_v1/page/definition/{title}"))?;
            let senses: Vec<Value> = reply["en"].as_array().into_iter().flatten().filter_map(sense).take(4).collect();
            Ok((!senses.is_empty()).then(|| {
                json!({ "kind": "definition", "word": word, "senses": senses,
                        "source": { "name": "Wiktionary, CC BY-SA 4.0", "url": format!("https://en.wiktionary.org/wiki/{title}") } })
            }))
        }
    }
}

fn sense(part: &Value) -> Option<Value> {
    let meanings: Vec<String> = part["definitions"]
        .as_array()?
        .iter()
        .map(|definition| plain_text(definition["definition"].as_str().unwrap_or_default()))
        .filter(|meaning| !meaning.is_empty())
        .take(3)
        .collect();
    (!meanings.is_empty()).then(|| json!({ "part": part["partOfSpeech"], "meanings": meanings }))
}

/// The best known place of that name. Places hardly anyone lives in are not
/// meant: there is a village for almost every word.
fn find_place(name: &str, get: impl Fn(&str) -> Result<Value>) -> Result<Option<Value>> {
    const FEW: u64 = 1000;
    // "paris, france" and "paris france" mean Paris.
    let (city, rest) = name.split_once(',').unwrap_or((name, ""));
    let url = |name: &str| {
        let name = urlencoding::encode(name.trim()).into_owned();
        format!("https://geocoding-api.open-meteo.com/v1/search?name={name}&count=10&language=en&format=json")
    };
    let mut wanted = rest.trim().to_string();
    let mut reply = get(&url(city))?;
    if reply["results"].is_null() {
        let Some((city, rest)) = name.split_once(' ') else { return Ok(None) };
        wanted = rest.to_string();
        reply = get(&url(city))?;
    }
    let lives_in = |place: &Value| place["population"].as_u64().unwrap_or(0);
    let is_within = |place: &&Value| {
        wanted.is_empty()
            || ["country", "admin1", "country_code"].iter().any(|k| place[*k].as_str().is_some_and(|v| v.to_lowercase() == wanted))
    };
    // A country has its own entry without inhabitants; its code starts "PCL".
    let is_country = |place: &Value| place["feature_code"].as_str().is_some_and(|code| code.starts_with("PCL"));
    let places = reply["results"].as_array().into_iter().flatten();
    let best = places.filter(is_within).filter(|p| lives_in(p) >= FEW || is_country(p)).max_by_key(|p| lives_in(p));
    Ok(best.cloned())
}

fn place_name(place: &Value) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for key in ["name", "admin1", "country"] {
        parts.extend(place[key].as_str().filter(|part| !part.is_empty() && !parts.contains(part)));
    }
    parts.join(", ")
}

/// The weather codes of the World Meteorological Organization in words.
fn sky(code: &Value) -> &'static str {
    match code.as_u64() {
        Some(0) => "Clear",
        Some(1) => "Mostly clear",
        Some(2) => "Partly cloudy",
        Some(3) => "Cloudy",
        Some(45 | 48) => "Fog",
        Some(51..=57) => "Drizzle",
        Some(61..=67) => "Rain",
        Some(71..=77) => "Snow",
        Some(80..=82) => "Showers",
        Some(85 | 86) => "Snow showers",
        Some(95..=99) => "Thunderstorm",
        _ => "",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queries_for_cards_are_recognized() {
        let weather = |place: &str| Some(Request::Weather { place: place.to_string() });
        assert_eq!(parse("Weather in Chennai"), weather("chennai"));
        assert_eq!(parse("what is the weather in new york today?"), weather("new york"));
        assert_eq!(parse("london weather"), weather("london"));
        assert_eq!(parse("london weather forecast"), weather("london"));
        let time = |place: &str| Some(Request::Time { place: place.to_string() });
        assert_eq!(parse("time in tokyo"), time("tokyo"));
        assert_eq!(parse("what time is it in new york"), time("new york"));
        let money = |amount, from, to| Some(Request::Currency { amount, from, to });
        assert_eq!(parse("100 usd to inr"), money(100.0, "USD", "INR"));
        assert_eq!(parse("$1,500.50 in rupees"), money(1500.5, "USD", "INR"));
        assert_eq!(parse("eur inr"), money(1.0, "EUR", "INR"));
        assert_eq!(parse("dollar to rupees"), money(1.0, "USD", "INR"));
        let word = |word: &str| Some(Request::Definition { word: word.to_string() });
        assert_eq!(parse("define serendipity"), word("serendipity"));
        assert_eq!(parse("ephemeral meaning"), word("ephemeral"));
        assert_eq!(parse("what does ubiquitous mean?"), word("ubiquitous"));
    }

    #[test]
    fn other_queries_get_no_card() {
        for query in [
            "", "weather", "weather channel", "space weather", "how the weather works", "10 km to miles", "usd", "usd to usd",
            "time", "time travel", "prime time", "define", "mean", "in to in", "5 in to cm", "meaning of life the universe and everything",
        ] {
            assert_eq!(parse(query), None, "{query}");
        }
    }

    #[test]
    fn weather_is_for_the_largest_place_of_that_name() {
        let get = |url: &str| {
            Ok(if url.contains("geocoding") {
                json!({ "results": [
                    { "name": "Paris", "admin1": "Texas", "country": "United States", "population": 24000, "latitude": 33.6, "longitude": -95.5 },
                    { "name": "Paris", "admin1": "Paris", "country": "France", "population": 2100000, "latitude": 48.8, "longitude": 2.3 },
                ] })
            } else {
                json!({ "current": { "temperature_2m": if url.contains("latitude=48.8") { 7.5 } else { 20.0 }, "weather_code": 61 },
                        "daily": { "time": ["2027-01-01"], "weather_code": [0], "temperature_2m_max": [9.0], "temperature_2m_min": [3.0],
                                   "precipitation_probability_max": [10] } })
            })
        };
        let card = |place: &str| answer(&Request::Weather { place: place.into() }, get).unwrap().unwrap();
        let paris = card("paris");
        assert_eq!((&paris["place"], &paris["temperature"], &paris["sky"]), (&json!("Paris, France"), &json!(7.5), &json!("Rain")));
        assert_eq!(paris["days"][0]["sky"], "Clear");
        assert_eq!(card("paris, texas")["temperature"], 20.0);
    }

    #[test]
    fn unknown_things_give_no_card() {
        let nothing = |_: &str| Ok(Value::Null);
        for request in [
            Request::Weather { place: "x".into() },
            Request::Time { place: "x y".into() },
            Request::Definition { word: "x".into() },
            Request::Currency { amount: 1.0, from: "USD", to: "INR" },
        ] {
            assert!(answer(&request, nothing).unwrap().is_none(), "{request:?}");
        }
    }

    #[test]
    fn definitions_lose_their_markup() {
        let get = |_: &str| {
            Ok(json!({ "en": [{ "partOfSpeech": "Noun", "definitions": [
                { "definition": "A <a href=\"/wiki/happy\">happy</a> find." }, { "definition": "" }] }] }))
        };
        let card = answer(&Request::Definition { word: "serendipity".into() }, get).unwrap().unwrap();
        assert_eq!(card["senses"], json!([{ "part": "Noun", "meanings": ["A happy find."] }]));
    }
}
