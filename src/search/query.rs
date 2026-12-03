//! Turn free text into a safe FTS5 MATCH expression (OR of quoted terms).

use std::collections::HashSet;

const MAX_TERMS: usize = 80;
const STOP: &[&str] = &[
    "a", "an", "and", "are", "as", "at", "be", "been", "but", "by", "can", "do", "for", "from", "has", "have", "if", "in", "into", "is", "it", "its", "may", "not", "of", "on", "or", "our", "should", "so", "such", "that", "the", "their", "then",
    "there", "these", "this", "to", "we", "was", "were", "will", "with", "would", "near",
];

fn is_key_start(w: &str) -> bool {
    w.len() >= 2 && w.chars().all(|c| c.is_ascii_alphabetic())
}

/// Returns `None` when nothing searchable is left. Every term is double-quoted, so
/// operators (`AND`, `NEAR`, `-`, `:`, `*`, `"`) in user text are plain tokens.
/// Jira keys like `CAP-123` additionally become a phrase `"cap 123"`.
pub fn to_match(input: &str) -> Option<String> {
    let mut seen = HashSet::new();
    let mut terms: Vec<String> = Vec::new();
    let mut push = |t: String, terms: &mut Vec<String>| {
        if seen.insert(t.clone()) {
            terms.push(t);
        }
    };
    let words: Vec<&str> = input.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).collect();
    for (i, w) in words.iter().enumerate() {
        let lw = w.to_lowercase();
        // A key looks like WORD-123 in the original text: alpha word, hyphen, digits.
        if is_key_start(w) && i + 1 < words.len() && words[i + 1].chars().all(|c| c.is_ascii_digit()) && input.contains(&format!("{w}-{}", words[i + 1])) {
            push(format!("\"{lw} {}\"", words[i + 1]), &mut terms);
        }
        if STOP.contains(&lw.as_str()) || (lw.chars().count() < 2 && !lw.chars().all(|c| c.is_ascii_digit())) {
            continue;
        }
        push(format!("\"{lw}\""), &mut terms);
    }
    terms.truncate(MAX_TERMS);
    (!terms.is_empty()).then(|| terms.join(" OR "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn to_match_should_quote_every_term_and_neutralize_operators() {
        let m = to_match("foo AND bar NEAR/3 baz OR \"quoted\" col:val -neg *").unwrap();
        assert_eq!(m, "\"foo\" OR \"bar\" OR \"3\" OR \"baz\" OR \"quoted\" OR \"col\" OR \"val\" OR \"neg\"");
    }

    #[test]
    fn to_match_should_add_phrase_for_jira_keys() {
        let m = to_match("see CAP-123 for details").unwrap();
        assert!(m.contains("\"cap 123\""), "{m}");
        assert!(m.contains("\"cap\"") && m.contains("\"123\""), "{m}");
    }

    #[test]
    fn to_match_should_drop_stopwords_dedupe_and_return_none_when_empty() {
        assert_eq!(to_match("the Karpenter karpenter of").unwrap(), "\"karpenter\"");
        assert_eq!(to_match("the of and ::: -- \"\""), None);
        assert_eq!(to_match(""), None);
    }

    #[test]
    fn to_match_should_cap_term_count() {
        let long: String = (0..500).map(|i| format!("w{i} ")).collect();
        assert_eq!(to_match(&long).unwrap().matches(" OR ").count(), MAX_TERMS - 1);
    }
}
