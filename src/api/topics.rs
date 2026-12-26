//! Subjects with a tab of their own: a search in one of them only finds pages
//! of sites about it.

use crate::index::Index;

pub struct Topic {
    pub name: &'static str,
    pub sites: &'static [&'static str],
}

/// For the hosted site, `hosted/nexus.toml` and `hosted/seeds.txt` list what
/// is crawled of these. The other shops do not let crawlers in; they are found
/// by their official address only.
pub const TOPICS: [Topic; 3] = [
    Topic {
        name: "recipes",
        sites: &[
            "allrecipes.com", "bbcgoodfood.com", "budgetbytes.com", "en.wikibooks.org", "hebbarskitchen.com",
            "indianhealthyrecipes.com", "kingarthurbaking.com", "loveandlemons.com", "minimalistbaker.com",
            "recipetineats.com", "sallysbakingaddiction.com", "sanjeevkapoor.com", "simplyrecipes.com",
            "smittenkitchen.com", "tarladalal.com", "themealdb.com", "vegrecipesofindia.com",
        ],
    },
    Topic {
        name: "health",
        sites: &[
            "betterhealth.vic.gov.au", "cancer.gov", "cdc.gov", "familydoctor.org", "healthdirect.gov.au", "healthline.com",
            "kidshealth.org", "mayoclinic.org", "medicalnewstoday.com", "medlineplus.gov", "my.clevelandclinic.org",
            "nemours.org", "nhs.uk", "nih.gov", "webmd.com", "who.int",
        ],
    },
    Topic {
        name: "shopping",
        sites: &[
            "adidas.com", "ajio.com", "aliexpress.com", "amazon.com", "amazon.in", "apple.com", "bestbuy.com",
            "boat-lifestyle.com", "consumerreports.org", "costco.com", "croma.com", "decathlon.in", "dell.com", "ebay.com",
            "etsy.com", "flipkart.com", "gsmarena.com", "hp.com", "ifixit.com", "ikea.com", "lego.com", "lenovo.com",
            "meesho.com", "myntra.com", "nike.com", "nike.in", "nykaa.com", "oneplus.in", "reliancedigital.in", "rtings.com", "samsung.com",
            "target.com", "techradar.com", "tomsguide.com", "uniqlo.com", "walmart.com",
        ],
    },
];

pub fn find(name: &str) -> Option<&'static Topic> {
    TOPICS.iter().find(|topic| topic.name == name)
}

/// The topics worth offering: those of which `index` has several sites.
pub fn available(index: &Index) -> Vec<&'static str> {
    const FEW: usize = 3;
    let domains: std::collections::HashSet<&str> = index.web.iter().map(|(_, page)| page.domain.as_str()).collect();
    let has = |site: &&&str| domains.iter().any(|domain| crate::webdoc::is_domain_or_subdomain(domain, site));
    TOPICS.iter().filter(|topic| topic.sites.iter().filter(has).count() >= FEW).map(|topic| topic.name).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn topics_are_offered_once_several_of_their_sites_are_indexed() {
        let dir = std::env::temp_dir().join(format!("nexus-topics-{}", std::process::id()));
        let cache = crate::storage::content_cache::ContentCache::new(dir.clone());
        let mut index = Index::new();
        let mut add = |host: &str| {
            let line = format!(r#"{{"url":"https://{host}/a","title":"A","text":"Text."}}"#);
            crate::web::import::import(&mut index, &cache, line.as_bytes()).unwrap();
            available(&index)
        };
        assert!(add("www.nhs.uk").is_empty());
        assert!(add("notcdc.gov").is_empty());
        assert!(add("www.nimh.nih.gov").is_empty());
        assert_eq!(add("cdc.gov"), ["health"]);
        let _ = std::fs::remove_dir_all(dir);
    }
}
