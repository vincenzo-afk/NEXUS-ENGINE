//! Pictures from Wikimedia Commons, all of which may be used freely under the
//! licence shown with them.

use super::plain_text;
use crate::error::Result;
use serde::Serialize;
use serde_json::Value;

const COMMONS: &str = "https://commons.wikimedia.org/w/api.php";
const ENCYCLOPEDIA: &str = "https://en.wikipedia.org/w/api.php";
const PER_PAGE: usize = 30;
/// Pictures whose name or category has one of these words are left out.
const NOT_SHOWN: [&str; 14] = [
    "nude", "nudes", "nudity", "naked", "porn", "pornographic", "sex", "sexual", "erotic", "erotica", "genitalia",
    "penis", "vulva", "topless",
];

#[derive(Debug, Serialize, PartialEq)]
pub struct Image {
    pub title: String,
    /// The page about the picture, with its author and licence.
    pub page: String,
    pub thumbnail: String,
    /// The same picture, larger.
    pub preview: String,
    pub width: u64,
    pub height: u64,
    pub author: String,
    pub license: String,
}

#[derive(Debug, Serialize)]
pub struct Images {
    pub images: Vec<Image>,
    pub has_more: bool,
}

/// The picture with this file name, if it may be shown.
pub fn named(file: &str, get: impl Fn(&str) -> Result<Value>) -> Result<Option<Image>> {
    let file = urlencoding::encode(file).into_owned();
    let reply = get(&format!(
        "{COMMONS}?action=query&format=json&prop=imageinfo&iiprop=url%7Csize%7Cextmetadata&iiurlwidth=330\
         &iiextmetadatafilter=LicenseShortName%7CArtist%7CCategories&titles=File%3A{file}"
    ))?;
    Ok(read(&reply).into_iter().next())
}

/// Page `page` (from 1) of the pictures for `query`.
pub fn find(query: &str, page: usize, get: impl Fn(&str) -> Result<Value>) -> Result<Images> {
    let words = urlencoding::encode(query.trim()).into_owned();
    let details = "prop=imageinfo&iiprop=url%7Csize%7Cextmetadata&iiurlwidth=330\
                   &iiextmetadatafilter=LicenseShortName%7CArtist%7CCategories&format=json&action=query";
    let search = format!(
        "{COMMONS}?{details}&generator=search&gsrnamespace=6&gsrlimit={PER_PAGE}&gsroffset={}\
         &gsrsearch={words}%20filetype%3Abitmap",
        (page - 1) * PER_PAGE
    );
    let mut reply = get(&search)?;
    // Its search is often too busy for a moment.
    for _ in 0..2 {
        if reply["error"].is_null() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(400));
        reply = get(&search)?;
    }
    if reply["error"].is_null() {
        return Ok(Images { images: read(&reply), has_more: !reply["continue"].is_null() });
    }
    log::warn!("picture search: {}", reply["error"]["code"]);
    if page > 1 {
        return Err(crate::error::NexusError::Other("the picture service is busy".to_string()));
    }
    // The pictures in the encyclopedia article need no search.
    let article = urlencoding::encode(&capitalized(query)).into_owned();
    let titles = format!("{words}%7C{article}");
    let reply = get(&format!("{ENCYCLOPEDIA}?{details}&generator=images&gimlimit=50&redirects=1&titles={titles}"))?;
    let mut images = read(&reply);
    // Articles also have icons and maps drawn as vectors.
    images.retain(|image| !image.page.to_lowercase().ends_with(".svg"));
    if images.is_empty() {
        return Err(crate::error::NexusError::Other("the picture service is busy".to_string()));
    }
    Ok(Images { images, has_more: false })
}

/// "taj mahal" -> "Taj Mahal", as articles about names are called.
fn capitalized(query: &str) -> String {
    let words = query.split_whitespace().map(|word| {
        let mut letters = word.chars();
        letters.next().map_or_else(String::new, |first| first.to_uppercase().chain(letters).collect())
    });
    words.collect::<Vec<String>>().join(" ")
}

fn read(reply: &Value) -> Vec<Image> {
    let Some(pages) = reply["query"]["pages"].as_object() else { return Vec::new() };
    let mut pages: Vec<&Value> = pages.values().collect();
    pages.sort_by_key(|page| page["index"].as_i64().unwrap_or(i64::MAX));
    pages.into_iter().filter_map(read_one).collect()
}

fn read_one(page: &Value) -> Option<Image> {
    let info = &page["imageinfo"][0];
    let about = |name: &str| plain_text(info["extmetadata"][name]["value"].as_str().unwrap_or_default());
    let file = page["title"].as_str()?.split_once(':')?.1;
    let title = file.rsplit_once('.').map_or(file, |(name, _)| name).replace('_', " ");
    let described = format!("{title} {}", about("Categories")).to_lowercase();
    if described.split(|c: char| !c.is_alphanumeric()).any(|word| NOT_SHOWN.contains(&word)) {
        return None;
    }
    // The address ends in parameters that only count visits.
    let address = |url: &Value| Some(url.as_str()?.split('?').next()?.to_string());
    let thumbnail = address(&info["thumburl"])?;
    // Small pictures have no larger version.
    let preview = address(&info["responsiveUrls"]["2"]).unwrap_or_else(|| thumbnail.clone());
    let page = info["descriptionurl"].as_str()?.to_string();
    if ![&thumbnail, &preview, &page].iter().all(|url| url.starts_with("https://")) {
        return None;
    }
    let author: String = about("Artist").chars().take(80).collect();
    Some(Image {
        title,
        page,
        thumbnail,
        preview,
        width: info["thumbwidth"].as_u64()?,
        height: info["thumbheight"].as_u64()?,
        author,
        license: about("LicenseShortName"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn picture(index: i64, title: &str, categories: &str) -> Value {
        json!({ "index": index, "title": title, "imageinfo": [{
            "thumburl": "https://thumb.wikimedia.org/a.jpg?utm_source=x", "thumbwidth": 330, "thumbheight": 200,
            "descriptionurl": "https://commons.wikimedia.org/wiki/File:A.jpg",
            "extmetadata": { "Artist": { "value": "<a href=\"x\">Ann</a>" }, "LicenseShortName": { "value": "CC BY 4.0" },
                             "Categories": { "value": categories } } }] })
    }

    #[test]
    fn pictures_come_in_order_with_their_licence() {
        let reply = json!({ "continue": {}, "query": { "pages": {
            "1": picture(2, "File:Second one.jpg", "Art"),
            "2": picture(1, "File:First_one.jpg", "Art"),
            "3": picture(3, "File:Beach.jpg", "Art|Nude people"),
        } } });
        let found = find("one", 1, |_| Ok(reply.clone())).unwrap();
        assert_eq!(found.images.iter().map(|i| i.title.as_str()).collect::<Vec<_>>(), ["First one", "Second one"]);
        assert_eq!((found.images[0].author.as_str(), found.images[0].license.as_str()), ("Ann", "CC BY 4.0"));
        assert_eq!(found.images[0].thumbnail, "https://thumb.wikimedia.org/a.jpg");
        assert_eq!(found.images[0].preview, found.images[0].thumbnail);
        assert!(found.has_more);
    }

    #[test]
    fn a_busy_search_falls_back_to_the_article() {
        let get = |url: &str| {
            Ok(if url.starts_with(COMMONS) {
                json!({ "error": { "code": "busy" } })
            } else {
                assert!(url.contains("taj%20mahal%7CTaj%20Mahal"), "{url}");
                json!({ "query": { "pages": { "1": picture(0, "File:Taj.jpg", "") } } })
            })
        };
        assert_eq!(find("taj mahal", 1, get).unwrap().images.len(), 1);
        assert!(find("taj mahal", 2, get).is_err());
    }
}
