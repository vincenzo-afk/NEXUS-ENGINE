//! Singular and plural forms of English words, so that a search for
//! "vaccines" also finds the page about "vaccine".
//!
//! Applied to the words of a query, never to the index: the index keeps
//! words as they were written, quoted words stay exact, and a guess that is
//! not a real word costs nothing because no document contains it.

/// Pairs no rule covers, singular first.
const IRREGULAR: &[(&str, &str)] = &[
    ("analysis", "analyses"),
    ("bacterium", "bacteria"),
    ("child", "children"),
    ("crisis", "crises"),
    ("criterion", "criteria"),
    ("foot", "feet"),
    ("fungus", "fungi"),
    ("goose", "geese"),
    ("half", "halves"),
    ("index", "indices"),
    ("knife", "knives"),
    ("leaf", "leaves"),
    ("life", "lives"),
    ("man", "men"),
    ("matrix", "matrices"),
    ("mouse", "mice"),
    ("person", "people"),
    ("phenomenon", "phenomena"),
    ("shelf", "shelves"),
    ("thief", "thieves"),
    ("tooth", "teeth"),
    ("vertex", "vertices"),
    ("wife", "wives"),
    ("wolf", "wolves"),
    ("woman", "women"),
];

/// Words that look like a plural of something they have nothing to do with,
/// or that something is much rarer.
const NOT_PLURAL: &[&str] = &[
    "always", "james", "mars", "news", "perhaps", "series", "species", "texas", "wales",
];

/// The other number of `word`: its plurals if it is a singular, its
/// singulars if it is a plural. Guesses, some of which are not words.
/// `word` must already be normalized.
pub fn other_forms(word: &str) -> Vec<String> {
    if word.len() < 3 || !word.bytes().all(|b| b.is_ascii_lowercase()) || NOT_PLURAL.contains(&word) {
        return Vec::new();
    }
    let irregular: Vec<String> = IRREGULAR
        .iter()
        .filter_map(|&(one, many)| match word {
            _ if word == one => Some(many),
            _ if word == many => Some(one),
            _ => None,
        })
        .map(str::to_string)
        .collect();
    if !irregular.is_empty() {
        return irregular;
    }

    let mut forms = Vec::new();
    let hisses = |stem: &str| ["s", "x", "z", "ch", "sh"].iter().any(|end| stem.ends_with(end));
    // "physics", "virus", "analysis" and "glass" are not plurals.
    let is_plural = word.len() > 3
        && word.ends_with('s')
        && !["ss", "us", "is", "ics"].iter().any(|end| word.ends_with(end));
    if is_plural {
        forms.push(word[..word.len() - 1].to_string());
        if let Some(stem) = word.strip_suffix("ies") {
            forms.push(format!("{stem}y"));
        } else if let Some(stem) = word.strip_suffix("es").filter(|s| hisses(s) || s.ends_with('o')) {
            forms.push(stem.to_string());
        }
    } else if hisses(word) {
        forms.push(format!("{word}es"));
    } else {
        forms.push(format!("{word}s"));
        if let Some(stem) = word.strip_suffix('y') {
            forms.push(format!("{stem}ies"));
        } else if word.ends_with('o') {
            forms.push(format!("{word}es"));
        }
    }
    forms
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn singular_and_plural_find_each_other() {
        for (one, many) in [
            ("vaccine", "vaccines"),
            ("battery", "batteries"),
            ("movie", "movies"),
            ("volcano", "volcanoes"),
            ("photo", "photos"),
            ("box", "boxes"),
            ("church", "churches"),
            ("virus", "viruses"),
            ("house", "houses"),
            ("child", "children"),
            ("day", "days"),
        ] {
            assert!(other_forms(one).iter().any(|f| f == many), "{one} -> {:?}", other_forms(one));
            assert!(other_forms(many).iter().any(|f| f == one), "{many} -> {:?}", other_forms(many));
        }
    }

    #[test]
    fn leaves_other_words_alone() {
        for word in ["news", "is", "c", "x86", "größe", "species"] {
            assert!(other_forms(word).is_empty(), "{word}");
        }
        assert!(!other_forms("physics").contains(&"physic".to_string()));
        assert!(!other_forms("glass").contains(&"glas".to_string()));
    }
}
