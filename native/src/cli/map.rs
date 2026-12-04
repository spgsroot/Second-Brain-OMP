//! `map`: self-contained HTML overview: tree, rendered Markdown, radial graph.
//! Layout (BFS levels, leaf-weighted angles) is computed here; the browser
//! template and its JavaScript are the upstream asset, verbatim.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::path::Path;

use pulldown_cmark::{html, Options, Parser};

use crate::cli::doc::{area_of, doc_edges, Corpus};
use crate::cli::json::Json;
use crate::cli::map_template::MAP_HTML;
use crate::cli::util::atomic_write_str;

pub struct MapResult {
    pub out: String,
    pub files: usize,
    pub refs: usize,
    pub unreached: usize,
    pub pretty: bool,
}

struct Node {
    id: String,
    label: String,
    kind: &'static str,
    area: String,
    size: usize,
    rel: Option<String>,
    lvl: i64,
    ang: f64,
    root: bool,
}

struct Edge {
    s: String,
    t: String,
    kind: &'static str,
    lt: Option<String>,
    tree: bool,
}

pub fn execute(root: &Path, out: &Path) -> crate::Result<MapResult> {
    let corpus = Corpus::load(root);
    let known = corpus.known();
    let mut files = Json::obj();
    let mut entries: Vec<(String, String, usize, String)> = Vec::new();
    let mut bytes = 0usize;
    for doc in &corpus.docs {
        let area = area_of(&doc.key);
        let rendered = render_markdown(doc.body());
        let size = doc.size();
        bytes += size;
        let mut entry = Json::obj();
        entry.push("rel", doc.key.clone());
        entry.push("area", area.clone());
        entry.push("title", doc.meta.title.clone());
        entry.push("size", size);
        entry.push("html", rendered);
        entry.push("type", doc.meta.node_type.clone());
        entry.push("status", doc.meta.status.clone());
        files.push(doc.key.clone(), entry);
        entries.push((doc.key.clone(), area, size, doc.meta.title.clone()));
    }

    let mut edges: Vec<Edge> = Vec::new();
    for doc in &corpus.docs {
        for (destination, link_type, kind) in doc_edges(doc, &known) {
            if kind == "doc" && destination != doc.key {
                edges.push(Edge {
                    s: doc.key.clone(),
                    t: destination,
                    kind: "ref",
                    lt: Some(link_type),
                    tree: false,
                });
            }
        }
    }
    let areas: BTreeSet<String> = entries.iter().map(|(_, area, _, _)| area.clone()).collect();
    let mut nodes: Vec<Node> = areas
        .iter()
        .map(|area| Node {
            id: format!("area::{area}"),
            label: area.clone(),
            kind: "area",
            area: area.clone(),
            size: 0,
            rel: None,
            lvl: 0,
            ang: 0.0,
            root: false,
        })
        .collect();
    for (key, area, size, title) in &entries {
        nodes.push(Node {
            id: key.clone(),
            label: title.clone(),
            kind: "doc",
            area: area.clone(),
            size: *size,
            rel: Some(key.clone()),
            lvl: 0,
            ang: 0.0,
            root: false,
        });
    }
    for (key, area, _, _) in &entries {
        edges.push(Edge {
            s: format!("area::{area}"),
            t: key.clone(),
            kind: "own",
            lt: None,
            tree: false,
        });
    }

    let node_ids: HashMap<&str, usize> = nodes
        .iter()
        .enumerate()
        .map(|(index, node)| (node.id.as_str(), index))
        .collect();
    let root_id = ["AGENTS.md", "CLAUDE.md", "README.md"]
        .iter()
        .find(|candidate| node_ids.contains_key(**candidate))
        .map(|candidate| (*candidate).to_owned())
        .or_else(|| nodes.first().map(|node| node.id.clone()))
        .unwrap_or_default();

    let mut adjacency: HashMap<String, BTreeSet<String>> = HashMap::new();
    for edge in &edges {
        adjacency
            .entry(edge.s.clone())
            .or_default()
            .insert(edge.t.clone());
        adjacency
            .entry(edge.t.clone())
            .or_default()
            .insert(edge.s.clone());
    }
    let mut level: HashMap<String, i64> = HashMap::new();
    let mut parents: Vec<(String, Option<String>)> = Vec::new();
    let mut queue: VecDeque<String> = VecDeque::new();
    if !root_id.is_empty() {
        level.insert(root_id.clone(), 0);
        parents.push((root_id.clone(), None));
        queue.push_back(root_id.clone());
    }
    while let Some(current) = queue.pop_front() {
        let current_level = level[&current];
        if let Some(neighbors) = adjacency.get(&current) {
            for neighbor in neighbors {
                if !level.contains_key(neighbor) {
                    level.insert(neighbor.clone(), current_level + 1);
                    parents.push((neighbor.clone(), Some(current.clone())));
                    queue.push_back(neighbor.clone());
                }
            }
        }
    }
    let mut children: HashMap<String, Vec<String>> = HashMap::new();
    for (node, parent) in &parents {
        if let Some(parent) = parent {
            children
                .entry(parent.clone())
                .or_default()
                .push(node.clone());
        }
    }
    let mut leaves: HashMap<String, usize> = HashMap::new();
    for (node, _) in parents.iter().rev() {
        let count = match children.get(node) {
            Some(children) if !children.is_empty() => children
                .iter()
                .map(|child| leaves.get(child).copied().unwrap_or(1))
                .sum(),
            _ => 1,
        };
        leaves.insert(node.clone(), count);
    }
    let mut angles: HashMap<String, f64> = HashMap::new();
    let mut stack: Vec<(String, f64, f64)> = if root_id.is_empty() {
        Vec::new()
    } else {
        vec![(root_id.clone(), 0.0, std::f64::consts::TAU)]
    };
    while let Some((node, start, end)) = stack.pop() {
        angles.insert(node.clone(), (start + end) / 2.0);
        let mut kids = children.get(&node).cloned().unwrap_or_default();
        kids.sort();
        if kids.is_empty() {
            continue;
        }
        let total: usize = kids
            .iter()
            .map(|kid| leaves.get(kid).copied().unwrap_or(1))
            .sum::<usize>()
            .max(1);
        let mut cursor = start;
        for kid in kids {
            let span = (end - start) * leaves.get(&kid).copied().unwrap_or(1) as f64 / total as f64;
            stack.push((kid, cursor, cursor + span));
            cursor += span;
        }
    }
    let max_level = level.values().copied().max().unwrap_or(0);
    let unreached: Vec<String> = nodes
        .iter()
        .filter(|node| !level.contains_key(&node.id))
        .map(|node| node.id.clone())
        .collect();
    for (index, node) in unreached.iter().enumerate() {
        level.insert(node.clone(), max_level + 1);
        angles.insert(
            node.clone(),
            std::f64::consts::TAU * index as f64 / unreached.len().max(1) as f64,
        );
    }
    for node in &mut nodes {
        node.lvl = level.get(&node.id).copied().unwrap_or(max_level + 1);
        node.ang = round4(angles.get(&node.id).copied().unwrap_or(0.0));
        node.root = node.id == root_id;
    }
    let mut tree_edges: HashSet<(String, String)> = HashSet::new();
    for (node, parent) in &parents {
        if let Some(parent) = parent {
            tree_edges.insert((parent.clone(), node.clone()));
        }
    }
    for edge in &mut edges {
        edge.tree = tree_edges.contains(&(edge.s.clone(), edge.t.clone()))
            || tree_edges.contains(&(edge.t.clone(), edge.s.clone()));
    }

    let node_json: Vec<Json> = nodes
        .iter()
        .map(|node| {
            let mut value = Json::obj();
            value.push("id", node.id.clone());
            value.push("label", node.label.clone());
            value.push("kind", node.kind);
            value.push("area", node.area.clone());
            value.push("size", node.size);
            if let Some(rel) = &node.rel {
                value.push("rel", rel.clone());
            }
            value.push("lvl", node.lvl);
            value.push("ang", node.ang);
            value.push("root", node.root);
            value
        })
        .collect();
    let edge_json: Vec<Json> = edges
        .iter()
        .map(|edge| {
            let mut value = Json::obj();
            value.push("s", edge.s.clone());
            value.push("t", edge.t.clone());
            value.push("kind", edge.kind);
            if let Some(link_type) = &edge.lt {
                value.push("lt", link_type.clone());
            }
            value.push("tree", edge.tree);
            value
        })
        .collect();
    let refs = edges.iter().filter(|edge| edge.kind == "ref").count();

    let mut stats = Json::obj();
    stats.push("files", entries.len());
    stats.push("areas", areas.len());
    stats.push("refs", refs);
    stats.push("bytes", bytes);
    stats.push("maxlvl", max_level);
    stats.push("unreached", unreached.len());
    stats.push("pretty", true);

    let mut data = Json::obj();
    data.push("files", files);
    data.push("nodes", Json::Arr(node_json));
    data.push("edges", Json::Arr(edge_json));
    data.push("root", root_id);
    data.push("stats", stats);

    let payload = data.compact().replace("</", "<\\/");
    let root_name = root
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let document = MAP_HTML
        .replace("__DATA__", &payload)
        .replace("__ROOTNAME__", &root_name);
    atomic_write_str(out, &document)?;
    Ok(MapResult {
        out: out.to_string_lossy().into_owned(),
        files: entries.len(),
        refs,
        unreached: unreached.len(),
        pretty: true,
    })
}

pub fn format(result: &MapResult) -> String {
    let warning = if result.pretty {
        String::new()
    } else {
        "  (raw md — `pip install markdown` для рендера)".to_owned()
    };
    format!(
        "✓ map: {} · {} файлов · {} ссылок · {} вне индекса{}",
        result.out, result.files, result.refs, result.unreached, warning
    )
}

fn round4(value: f64) -> f64 {
    (value * 10000.0).round_ties_even() / 10000.0
}

/// Markdown rendering for the browser view (Python-Markdown `extra` subset).
pub fn render_markdown(text: &str) -> String {
    let mut options = Options::empty();
    options.insert(Options::ENABLE_TABLES);
    options.insert(Options::ENABLE_FOOTNOTES);
    options.insert(Options::ENABLE_HEADING_ATTRIBUTES);
    let parser = Parser::new_ext(text, options);
    let mut rendered = String::with_capacity(text.len() + text.len() / 4);
    html::push_html(&mut rendered, parser);
    rendered
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};
    use std::fmt::Write as _;

    #[test]
    fn embedded_template_is_verbatim_upstream() {
        assert!(MAP_HTML.starts_with("<!doctype html>"));
        let mut hasher = Sha256::new();
        hasher.update(MAP_HTML.as_bytes());
        let mut digest = String::with_capacity(64);
        for byte in hasher.finalize() {
            let _ = write!(digest, "{byte:02x}");
        }
        assert_eq!(
            digest,
            "928114c4c042664df39f2cf37d05c28ec90fee9080ddb48b0ac3a37ff4bc3b6a"
        );
    }
}
