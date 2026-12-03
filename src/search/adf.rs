//! Flatten Atlassian Document Format (and plain strings) to searchable plain text.

use serde_json::Value;

const BLOCKS: &[&str] = &["paragraph", "heading", "listItem", "codeBlock", "blockquote", "tableRow", "panel", "rule", "mediaSingle", "decisionItem", "taskItem"];

pub fn flatten(v: &Value) -> String {
    let mut out = String::new();
    walk(v, &mut out);
    out.split('\n').map(|l| l.split_whitespace().collect::<Vec<_>>().join(" ")).filter(|l| !l.is_empty()).collect::<Vec<_>>().join("\n")
}

fn walk(v: &Value, out: &mut String) {
    match v {
        Value::String(s) => out.push_str(s),
        Value::Array(a) => a.iter().for_each(|n| walk(n, out)),
        Value::Object(o) => {
            let ty = o.get("type").and_then(Value::as_str).unwrap_or("");
            match ty {
                "text" => out.push_str(o.get("text").and_then(Value::as_str).unwrap_or("")),
                "hardBreak" => out.push('\n'),
                "mention" | "emoji" | "status" => out.push_str(o.get("attrs").and_then(|a| a.get("text")).and_then(Value::as_str).unwrap_or("")),
                "inlineCard" | "blockCard" | "embedCard" => out.push_str(o.get("attrs").and_then(|a| a.get("url")).and_then(Value::as_str).unwrap_or("")),
                "tableCell" | "tableHeader" => {
                    walk_children(o, out);
                    out.push(' ');
                }
                _ => walk_children(o, out),
            }
            if BLOCKS.contains(&ty) {
                out.push('\n');
            }
        }
        _ => {}
    }
}

fn walk_children(o: &serde_json::Map<String, Value>, out: &mut String) {
    if let Some(c) = o.get("content") {
        walk(c, out);
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn flatten_should_join_paragraphs_lists_and_marks() {
        let d = json!({"type":"doc","content":[
            {"type":"paragraph","content":[{"type":"text","text":"Hello "},{"type":"text","text":"world","marks":[{"type":"strong"}]}]},
            {"type":"bulletList","content":[
                {"type":"listItem","content":[{"type":"paragraph","content":[{"type":"text","text":"one"}]}]},
                {"type":"listItem","content":[{"type":"paragraph","content":[{"type":"text","text":"two"},{"type":"hardBreak"},{"type":"text","text":"three"}]}]}]}]});
        assert_eq!(flatten(&d), "Hello world\none\ntwo\nthree");
    }

    #[test]
    fn flatten_should_keep_mentions_cards_and_table_cells() {
        let d = json!({"type":"doc","content":[
            {"type":"paragraph","content":[{"type":"mention","attrs":{"text":"@bob"}},{"type":"text","text":" see "},{"type":"inlineCard","attrs":{"url":"https://x/y"}}]},
            {"type":"table","content":[{"type":"tableRow","content":[
                {"type":"tableCell","content":[{"type":"paragraph","content":[{"type":"text","text":"a"}]}]},
                {"type":"tableCell","content":[{"type":"paragraph","content":[{"type":"text","text":"b"}]}]}]}]}]});
        assert_eq!(flatten(&d), "@bob see https://x/y\na\nb");
    }

    #[test]
    fn flatten_should_accept_plain_string_and_null() {
        assert_eq!(flatten(&json!("  plain   text ")), "plain text");
        assert_eq!(flatten(&Value::Null), "");
    }
}
