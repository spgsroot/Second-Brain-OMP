//! Optional source bridge. No inference, network or cache access in the RPC loop.
use super::*;
use crate::policy::may_encode;

fn memory_ref(row: &Entry) -> Value {
    json!({"kind":"entry", "request":row.request,"source":row.key,"revision":journal::entry_digest(row)})
}

impl Runtime {
    fn document_for_encoding(&self, id: &str) -> Option<Value> {
        // Never request a pinned/historical revision here: it may no longer be on disk.
        let value = self.engine.read(id, None).ok()?;
        let body = value["text"].as_str()?;
        if body.len() > 256_000 || !may_encode(body) {
            return None;
        }
        Some(
            json!({"ref":{"kind":"source","request":"","source":id,"revision":value["revision"]},"body":body}),
        )
    }

    fn resolve_vector(&self, reference: &Value) -> Result<Option<Value>> {
        let source = text(reference, "source")?;
        let revision = text(reference, "revision")?;
        if reference["kind"] == "source" {
            return Ok(self
                .document_for_encoding(source)
                .filter(|doc| doc["ref"]["revision"] == revision)
                .map(|_| json!({"id":source,"revision":revision,"requiresRead":true})));
        }
        if reference["kind"] != "entry" {
            return Err("unknown semantic source".into());
        }
        let row = self.journal.read(text(reference, "request")?, source)?;
        Ok(row
            .filter(|r| {
                r.kind == "memory"
                    && r.refs.is_empty()
                    && journal::entry_digest(r) == revision
                    && may_encode(&r.summary)
            })
            .map(|r| self.checked_entry_value(r)))
    }

    pub(super) fn semantic(&mut self, id: &str, agent: &str, args: &Value) -> Result<Value> {
        if self.session(id, agent)?.paused {
            return Err("semantic processing paused".into());
        }
        let project = &self.binding.project;
        if args["project"] != *project {
            return Err("semantic project mismatch".into());
        }
        match text(args, "action")? {
            "open" => {
                let path = journal::journal_path(&self.binding.state_dir, project)?
                    .with_file_name("semantic.db");
                Ok(json!({"path":path}))
            }
            "allow" => Ok(json!(may_encode(text(args, "query")?))),
            "item" => {
                let reference = &args["ref"];
                let row = self
                    .journal
                    .read(text(reference, "request")?, text(reference, "source")?)?;
                Ok(row
                    .filter(|r| r.kind == "memory" && r.refs.is_empty() && may_encode(&r.summary))
                    .map(|r| json!({"ref":memory_ref(&r),"body":r.summary}))
                    .unwrap_or(Value::Null))
            }
            "page" => {
                let cursor = &args["cursor"];
                let mut rows = Vec::new();
                let mut next = Value::Null;
                if args["kind"] == "source" {
                    if cursor.is_null() {
                        self.refresh_search()?;
                    }
                    for key in self
                        .engine
                        .document_page(cursor.as_str().unwrap_or_default())?
                    {
                        if let Some(doc) = self.document_for_encoding(&key) {
                            rows.push(doc);
                        }
                        next = json!(key);
                    }
                } else {
                    for row in self.journal.memory_page(
                        cursor[0].as_str().unwrap_or_default(),
                        cursor[1].as_str().unwrap_or_default(),
                    )? {
                        if row.refs.is_empty() && may_encode(&row.summary) {
                            rows.push(json!({"ref":memory_ref(&row),"body":row.summary}));
                        }
                        next = json!([row.request, row.key]);
                    }
                }
                Ok(json!({"rows":rows,"next":next}))
            }
            "resolve" => {
                let refs = args["refs"]
                    .as_array()
                    .filter(|a| a.len() <= 16)
                    .ok_or("invalid semantic batch")?;
                let rows = refs
                    .iter()
                    .map(|r| self.resolve_vector(r))
                    .collect::<Result<Vec<_>>>()?;
                Ok(json!(rows))
            }
            _ => Err("unknown semantic action".into()),
        }
    }
}
