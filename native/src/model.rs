pub struct Document {
    pub id: String,
    pub title: String,
    pub description: String,
    pub aliases: Vec<String>,
    pub tags: Vec<String>,
    pub node_type: String,
    pub stale: bool,
    pub body: String, // Markdown without frontmatter; unchanged line endings normalized to LF for indexing.
    pub line_offset: usize, // frontmatter lines preceding body
}

pub struct Ranked {
    pub id: String,
    pub heading: String,
    pub line: usize,
    pub snippet: String,
}

/// One ranked source with the snapshot text needed for read-compatible excerpts.
pub struct Hit {
    pub id: String,
    pub revision: String,
    pub heading: String,
    pub line: usize,
    pub trust: String,
    pub status: String,
    pub stale: bool,
    pub snippet: String,
    pub text: String,
}
