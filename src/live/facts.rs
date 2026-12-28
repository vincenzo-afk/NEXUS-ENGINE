//! Facts and a picture about the subject of an encyclopedia article, from
//! Wikidata (public domain) and Wikimedia Commons.

use super::images::{self, Image};
use crate::error::Result;
use chrono::Datelike;
use serde_json::{json, Value};

const WIKIDATA: &str = "https://www.wikidata.org/w/api.php?action=wbgetentities&languages=en&format=json";
const MOST: usize = 8;
/// More than this of one kind is a list, not a fact.
const MOST_OF_A_KIND: usize = 3;

/// What is worth knowing at a glance, by the number of the property. A
/// subject has few of these, so one order serves people, places and works.
const FACTS: &[(&str, &str)] = &[
    ("P569", "Born"),
    ("P19", "Birthplace"),
    ("P570", "Died"),
    ("P106", "Occupation"),
    ("P26", "Spouse"),
    ("P36", "Capital"),
    ("P1082", "Population"),
    ("P2046", "Area"),
    ("P37", "Official language"),
    ("P38", "Currency"),
    ("P35", "Head of state"),
    ("P6", "Head of government"),
    ("P17", "Country"),
    ("P2044", "Elevation"),
    ("P2043", "Length"),
    ("P112", "Founder"),
    ("P571", "Founded"),
    ("P169", "Chief executive"),
    ("P159", "Headquarters"),
    ("P749", "Parent company"),
    ("P50", "Author"),
    ("P57", "Director"),
    ("P175", "Performer"),
    ("P161", "Cast"),
    ("P178", "Developer"),
    ("P577", "Released"),
    ("P171", "Family"),
    ("P2067", "Mass"),
];

/// The facts about the subject of the English article `title`, as JSON.
pub fn find(title: &str, get: impl Fn(&str) -> Result<Value>) -> Result<Option<Value>> {
    let title = urlencoding::encode(title.trim()).into_owned();
    let reply = get(&format!("{WIKIDATA}&sites=enwiki&titles={title}&redirects=yes&props=claims%7Cdescriptions"))?;
    let Some(entity) = reply["entities"].as_object().and_then(|found| found.values().next()) else { return Ok(None) };
    let Some(id) = entity["id"].as_str().filter(|_| entity["missing"].is_null()) else { return Ok(None) };
    let claims = &entity["claims"];

    let found: Vec<(&str, Vec<&Value>)> = FACTS
        .iter()
        .map(|(property, name)| (*name, current(&claims[*property])))
        .filter(|(_, values)| !values.is_empty())
        .collect();
    // Most values are subjects of their own, known only by number.
    let mut numbers: Vec<&str> = found.iter().flat_map(|(_, values)| values).filter_map(|value| value["value"]["id"].as_str()).collect();
    numbers.sort_unstable();
    numbers.dedup();
    numbers.truncate(50);
    let names = match numbers.is_empty() {
        true => Value::Null,
        false => get(&format!("{WIKIDATA}&ids={}&props=labels", numbers.join("%7C")))?,
    };
    let mut said: Vec<Vec<String>> = Vec::new();
    let mut facts: Vec<Value> = Vec::new();
    for (name, values) in &found {
        let values: Vec<String> = values.iter().filter_map(|value| in_words(value, &names)).collect();
        let mut sorted = values.clone();
        sorted.sort_unstable();
        // The founders of a website are also given as its authors.
        if facts.len() < MOST && !values.is_empty() && !said.contains(&sorted) {
            facts.push(json!({ "name": name, "value": values.join(", ") }));
            said.push(sorted);
        }
    }

    // The facts are worth showing without it.
    let picture = current(&claims["P18"]).first().and_then(|value| value["value"].as_str());
    let picture: Option<Image> = picture.and_then(|file| images::named(file, &get).ok().flatten());
    let website = current(&claims["P856"]).first().and_then(|value| value["value"].as_str()).filter(|url| url.starts_with("http"));
    if facts.is_empty() && picture.is_none() {
        return Ok(None);
    }
    Ok(Some(json!({
        "description": entity["descriptions"]["en"]["value"],
        "facts": facts,
        "image": picture,
        "website": website,
        "source": { "name": "Wikidata", "url": format!("https://www.wikidata.org/wiki/{id}") },
    })))
}

/// The values that hold today: the preferred ones if any are marked so, and
/// none that have ended or were found to be wrong.
fn current(statements: &Value) -> Vec<&Value> {
    let all = || {
        let statements = statements.as_array().into_iter().flatten();
        statements.filter(|s| s["mainsnak"]["snaktype"] == "value" && s["qualifiers"]["P582"].is_null())
    };
    let ranked = |rank: &str| -> Vec<&Value> {
        all().filter(|s| s["rank"] == rank).map(|s| &s["mainsnak"]["datavalue"]).take(MOST_OF_A_KIND).collect()
    };
    let preferred = ranked("preferred");
    if preferred.is_empty() { ranked("normal") } else { preferred }
}

fn in_words(value: &Value, names: &Value) -> Option<String> {
    let (kind, value) = (value["type"].as_str()?, &value["value"]);
    match kind {
        "wikibase-entityid" => Some(names["entities"][value["id"].as_str()?]["labels"]["en"]["value"].as_str()?.to_string()),
        "time" => date(value["time"].as_str()?, value["precision"].as_u64()?),
        "quantity" => {
            let amount: f64 = value["amount"].as_str()?.trim_start_matches('+').parse().ok()?;
            let unit = match value["unit"].as_str()?.rsplit('/').next()? {
                "1" => "",
                "Q712226" => " km²",
                "Q35852" => " ha",
                "Q25343" => " m²",
                "Q11573" => " m",
                "Q828224" => " km",
                "Q11570" => " kg",
                "Q3710" => " ft",
                "Q253276" => " mi",
                // Better no fact than one in an unknown measure.
                _ => return None,
            };
            Some(format!("{}{unit}", with_commas(amount)))
        }
        "string" => value.as_str().map(str::to_string),
        _ => None,
    }
}

/// "14,264,798" or "2,194.05".
fn with_commas(amount: f64) -> String {
    let text = format!("{:.2}", amount.abs());
    let (whole, part) = text.split_once('.').unwrap_or((&text, ""));
    let mut grouped = String::new();
    for (i, digit) in whole.chars().enumerate() {
        if i > 0 && (whole.len() - i) % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(digit);
    }
    let part = part.trim_end_matches('0');
    let sign = if amount < 0.0 { "-" } else { "" };
    if part.is_empty() { format!("{sign}{grouped}") } else { format!("{sign}{grouped}.{part}") }
}

/// "+1955-02-24T00:00:00Z" as "24 February 1955", or as much as is known.
fn date(time: &str, precision: u64) -> Option<String> {
    let is_bc = time.starts_with('-');
    let mut parts = time.get(1..)?.split('T').next()?.split('-');
    let year: i32 = parts.next()?.parse().ok()?;
    let year_text = if is_bc { format!("{year} BC") } else { year.to_string() };
    let day = chrono::NaiveDate::from_ymd_opt(2000, parts.next()?.parse::<u32>().ok()?.max(1), parts.next()?.parse::<u32>().ok()?.max(1));
    match precision {
        9 => Some(year_text),
        10 => Some(format!("{} {year_text}", day?.format("%B"))),
        11 => Some(format!("{} {} {year_text}", day?.day(), day?.format("%B"))),
        // Only the century or so is known.
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn statement(rank: &str, kind: &str, value: Value) -> Value {
        json!({ "rank": rank, "mainsnak": { "snaktype": "value", "datavalue": { "type": kind, "value": value } } })
    }

    #[test]
    fn facts_are_current_and_in_words() {
        let mut former = statement("normal", "wikibase-entityid", json!({ "id": "Q2" }));
        former["qualifiers"] = json!({ "P582": [{}] });
        let get = |url: &str| {
            Ok(if url.contains("titles=New%20Town") {
                json!({ "entities": { "Q9": { "id": "Q9", "descriptions": { "en": { "value": "a town" } }, "claims": {
                    "P1082": [
                        statement("normal", "quantity", json!({ "amount": "+5", "unit": "1" })),
                        statement("preferred", "quantity", json!({ "amount": "+14264798", "unit": "1" })),
                    ],
                    "P6": [former.clone(), statement("normal", "wikibase-entityid", json!({ "id": "Q1" }))],
                    "P50": [statement("normal", "wikibase-entityid", json!({ "id": "Q1" }))],
                    "P2046": [statement("normal", "quantity", json!({ "amount": "+3", "unit": "http://www.wikidata.org/entity/Q999" }))],
                    "P856": [statement("normal", "string", json!("javascript:alert(1)"))],
                } } } })
            } else {
                assert!(url.contains("ids=Q1&"), "{url}");
                json!({ "entities": { "Q1": { "labels": { "en": { "value": "Ann Lee" } } } } })
            })
        };
        let found = find("New Town", get).unwrap().unwrap();
        assert_eq!(found["facts"], json!([{ "name": "Population", "value": "14,264,798" }, { "name": "Head of government", "value": "Ann Lee" }]));
        assert_eq!((&found["description"], &found["website"]), (&json!("a town"), &Value::Null));
    }

    #[test]
    fn unknown_subjects_have_no_facts() {
        assert!(find("x", |_| Ok(json!({ "entities": { "-1": { "missing": "" } } }))).unwrap().is_none());
        assert!(find("x", |_| Ok(Value::Null)).unwrap().is_none());
    }

    #[test]
    fn dates_say_as_much_as_is_known() {
        assert_eq!(date("+1955-02-24T00:00:00Z", 11).unwrap(), "24 February 1955");
        assert_eq!(date("+1955-02-00T00:00:00Z", 10).unwrap(), "February 1955");
        assert_eq!(date("-0044-00-00T00:00:00Z", 9).unwrap(), "44 BC");
        assert_eq!(date("+1500-00-00T00:00:00Z", 7), None);
        assert_eq!((with_commas(2194.05), with_commas(999.0), with_commas(-1000.5)), ("2,194.05".into(), "999".into(), "-1,000.5".into()));
    }
}
