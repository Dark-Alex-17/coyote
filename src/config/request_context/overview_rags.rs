//! What the RAGs pop-up lists, read from the context.

use super::RequestContext;
use crate::config::rag_cache::RagKey;
use crate::config::{TEMP_RAG_NAME, paths};
use crate::utils::home_relative;
use serde::Deserialize;
use serde::de::IgnoredAny;
use std::collections::HashMap;
use std::fs::read_to_string;

/// A RAG `.rag <name>` can use.
#[derive(Debug, Clone)]
pub(crate) struct RagRow {
    pub(crate) name: String,
    /// The RAG's file, home-relative.
    pub(crate) path: String,
    /// Why the file does not read, when it does not.
    pub(crate) settings: Result<RagSettings, String>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct RagSettings {
    pub(crate) embedding_model: String,
    #[serde(default)]
    pub(crate) chunk_size: usize,
    #[serde(default)]
    pub(crate) chunk_overlap: usize,
    #[serde(default)]
    pub(crate) top_k: usize,
    #[serde(default)]
    pub(crate) reranker_model: Option<String>,
    #[serde(default)]
    pub(crate) document_paths: Vec<String>,
    /// The files embedded, by file id; only their count is shown, so
    /// their documents are skipped unread.
    #[serde(default)]
    files: HashMap<usize, IgnoredAny>,
}

impl RagSettings {
    pub(crate) fn file_count(&self) -> usize {
        self.files.len()
    }
}

/// The RAG in use: one listed by name, or the temporary one, which has
/// no name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ActiveRag {
    pub(crate) name: Option<String>,
    pub(crate) attached: bool,
}

impl RequestContext {
    /// Every RAG in the RAGs dir by name, each read from its file. The
    /// temporary RAG's file is only left over from its last wizard, so it
    /// is not listed.
    pub(crate) fn rag_rows(&self) -> Vec<RagRow> {
        paths::list_rags()
            .into_iter()
            .filter(|name| name != TEMP_RAG_NAME)
            .map(|name| {
                let path = paths::rags_dir().join(format!("{name}.yaml"));
                let settings = read_to_string(&path)
                    .map_err(|err| err.to_string())
                    .and_then(|contents| {
                        serde_yaml::from_str(&contents).map_err(|err| err.to_string())
                    });
                RagRow {
                    path: home_relative(&path),
                    name,
                    settings,
                }
            })
            .collect()
    }

    /// The RAG `.rag` put in use, if any; an agent's own RAG is not one.
    pub(crate) fn active_rag(&self) -> Option<ActiveRag> {
        let rag = self.rag.as_ref()?;
        let name = match &self.rag_key {
            Some(RagKey::Named(name)) => Some(name.clone()),
            Some(_) => return None,
            None => None,
        };
        Some(ActiveRag {
            name,
            attached: rag.is_attached(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AppState, WorkingMode};
    use crate::testing::TestConfigDirGuard;
    use serial_test::serial;
    use std::fs;
    use std::sync::Arc;

    #[test]
    #[serial]
    fn every_rag_file_lists_one_that_does_not_read_included() {
        let _guard = TestConfigDirGuard::new("rags-overview");
        let dir = paths::rags_dir();
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("docs.yaml"),
            "embedding_model: openai:text-embedding-3-small\nchunk_size: 1500\n\
             chunk_overlap: 75\ntop_k: 4\ndocument_paths:\n- README.md\n\
             files:\n  0:\n    hash: a\n    path: README.md\n    documents: []\n",
        )
        .unwrap();
        fs::write(dir.join("broken.yaml"), "chunk_size: [").unwrap();
        fs::write(dir.join("temp.yaml"), "embedding_model: x\n").unwrap();
        let ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Repl);

        let rows = ctx.rag_rows();

        let names: Vec<&str> = rows.iter().map(|row| row.name.as_str()).collect();
        assert_eq!(names, ["broken", "docs"]);
        assert!(rows[0].settings.is_err());
        let docs = rows[1].settings.as_ref().unwrap();
        assert_eq!(docs.embedding_model, "openai:text-embedding-3-small");
        assert_eq!(
            (docs.chunk_size, docs.chunk_overlap, docs.top_k),
            (1500, 75, 4)
        );
        assert_eq!(docs.reranker_model, None);
        assert_eq!(docs.document_paths, ["README.md"]);
        assert_eq!(docs.file_count(), 1);
        assert_eq!(rows[1].path, home_relative(&dir.join("docs.yaml")));
        assert_eq!(ctx.active_rag(), None);
    }
}
