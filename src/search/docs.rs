//! Markdown chunking by heading for doc indexing.

#[derive(Debug, PartialEq)]
pub struct Chunk {
    pub title: String,
    pub body: String,
}

const MAX_CHUNK: usize = 3000;

pub fn chunk_markdown(file_title: &str, text: &str) -> Vec<Chunk> {
    let mut chunks = Vec::new();
    let mut title = file_title.to_string();
    let mut body = String::new();
    let mut fence = false;
    let flush = |title: &str, body: &mut String, chunks: &mut Vec<Chunk>| {
        for piece in split_long(body.trim()) {
            chunks.push(Chunk { title: title.to_string(), body: piece });
        }
        body.clear();
    };
    for line in text.lines() {
        if line.trim_start().starts_with("```") {
            fence = !fence;
        }
        let heading = (!fence).then(|| line.trim_start_matches('#')).filter(|rest| line.starts_with('#') && rest.starts_with(' ') && line.len() - rest.len() <= 6);
        if let Some(rest) = heading {
            flush(&title, &mut body, &mut chunks);
            title = format!("{file_title} > {}", rest.trim());
        } else {
            body.push_str(line);
            body.push('\n');
        }
    }
    flush(&title, &mut body, &mut chunks);
    chunks
}

fn split_long(s: &str) -> Vec<String> {
    if s.is_empty() {
        return vec![];
    }
    let mut out = Vec::new();
    let mut cur = String::new();
    for para in s.split("\n\n") {
        if !cur.is_empty() && cur.len() + para.len() > MAX_CHUNK {
            out.push(std::mem::take(&mut cur));
        }
        cur.push_str(para);
        cur.push_str("\n\n");
    }
    if !cur.trim().is_empty() {
        out.push(cur);
    }
    out.into_iter().map(|p| p.trim().to_string()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunk_markdown_should_split_by_heading_and_ignore_fenced_hashes() {
        let md = "intro\n# A\nalpha\n```\n# not heading\n```\n## B\nbeta\n";
        let c = chunk_markdown("doc", md);
        let titles: Vec<&str> = c.iter().map(|c| c.title.as_str()).collect();
        assert_eq!(titles, ["doc", "doc > A", "doc > B"]);
        assert!(c[1].body.contains("# not heading"));
    }

    #[test]
    fn chunk_markdown_should_split_oversized_sections_and_skip_empty() {
        let big = (0..100).map(|i| format!("paragraph {i} {}", "x".repeat(100))).collect::<Vec<_>>().join("\n\n");
        let c = chunk_markdown("d", &format!("# H\n{big}\n# Empty\n"));
        assert!(c.len() > 1);
        assert!(c.iter().all(|c| c.body.len() <= MAX_CHUNK + 200 && c.title == "d > H"));
    }
}
