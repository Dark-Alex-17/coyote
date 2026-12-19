use self::splitter::*;

use crate::client::*;
use crate::config::*;
use crate::sandbox;
use crate::utils::*;

mod graph;
mod provider;
mod providers;
mod serde_vectors;
mod splitter;

use self::graph::{KnowledgeGraph, extract_entities};
use self::provider::RagProvider;
use self::providers::{DuckDbProvider, QdrantProvider, YamlProvider};
use crate::config::usage_ledger::{self, UsagePurpose, UsageTags};
use crate::hooks::RagSyncHooks;
use crate::prompt::{
    Prompter, can_ask, confirm, confirm_with_help, input, reask, require_human, required_input,
    select_closed,
};
use crate::sandbox::mcp_credentials;
use crate::vault::{Vault, interpolate_secrets};

use anyhow::{Context, Result, anyhow, bail};
use bm25::{Language, SearchEngine, SearchEngineBuilder};
use gman::SecretError;
use hnsw_rs::prelude::*;
use indexmap::{IndexMap, IndexSet};
use parking_lot::RwLock;
use petgraph::graph::NodeIndex;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    cmp::Ordering, collections::HashMap, env, fmt, fmt::Debug, fs, hash::Hash, path::Path,
    sync::Arc, time::Duration,
};
use tokio::time::sleep;

const BM25_SEED_SCORE: f32 = 0.5;

const RAG_TEMPLATE: &str = r#"Answer the query based on the context while respecting the rules. (user query, some textual context and rules, all inside xml tags)

<context>
__CONTEXT__
</context>

<sources>
__SOURCES__
</sources>

<rules>
- If you don't know, just say so.
- If you are not sure, ask for clarification.
- Answer in the same language as the user query.
- If the context appears unreadable or of poor quality, tell the user then answer as best as you can.
- If the answer is not in the context but you think you know the answer, explain that to the user then answer with your own knowledge.
- Answer directly and without using xml tags.
- When using information from the context, cite the relevant source from the <sources> section.
</rules>

<user_query>
__INPUT__
</user_query>"#;

pub struct Rag {
    app_config: Arc<AppConfig>,
    name: String,
    path: String,
    embedding_model: Model,
    bm25: SearchEngine<DocumentId>,
    provider: Box<dyn RagProvider>,
    data: RagData,
    last_sources: RwLock<Option<String>>,
    node_to_docs: IndexMap<u32, Vec<DocumentId>>,
}

impl Debug for Rag {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Rag")
            .field("name", &self.name)
            .field("path", &self.path)
            .field("embedding_model", &self.embedding_model)
            .field("data", &self.data)
            .finish()
    }
}

// CLONING A `Rag` DOES NOT SNAPSHOT ITS BACKING STORE.
//
// `provider.duplicate(&self.data)` is a true snapshot for YamlProvider only.
// DuckDbProvider Arc-clones one shared `Mutex<Connection>` over one file, and
// QdrantProvider addresses the same remote collection. So for those drivers the
// clone and the original are two views of ONE store.
//
// INVARIANT: after calling `rebuild_indexes` on a cloned `Rag`, the pre-clone
// instance MUST be discarded immediately and MUST NOT serve further queries.
// Cloning to READ is always fine; cloning to REBUILD makes the original a
// half-truth (pre-rebuild `data`, post-rebuild store). Note that reassigning
// `RequestContext.rag` drops only one holder of the old `Arc<Rag>` — forked
// request contexts, agents, captured inputs and the RAG cache keep theirs.
impl Clone for Rag {
    fn clone(&self) -> Self {
        Self {
            app_config: self.app_config.clone(),
            name: self.name.clone(),
            path: self.path.clone(),
            embedding_model: self.embedding_model.clone(),
            bm25: self.data.build_bm25(),
            provider: self.provider.duplicate(&self.data),
            node_to_docs: self.data.knowledge_graph.build_node_to_docs(),
            data: self.data.clone(),
            last_sources: RwLock::new(None),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct RagInitConfig {
    pub embedding_model: Option<String>,
    pub chunk_size: Option<usize>,
    pub chunk_overlap: Option<usize>,
    pub reranker_model: Option<String>,
    pub top_k: Option<usize>,
    pub batch_size: Option<usize>,
    pub extractor_model: Option<String>,
    pub extractor_prompt: Option<String>,
    pub graph_hops: Option<usize>,
    /// `None` -> "yaml"
    pub driver: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct GraphRagConfig {
    pub extractor_model: Option<String>,
    pub extractor_prompt: Option<String>,
    pub graph_hops: Option<usize>,
}

/// What the run lends a knowledge base build or refresh beyond its
/// config: the signal that aborts it, the hooks it fires and the prompter
/// for any setting left open.
pub struct RagInitRun<'a> {
    pub abort_signal: AbortSignal,
    pub sync_hooks: RagSyncHooks,
    pub prompter: &'a dyn Prompter,
}

impl Rag {
    fn create_embeddings_client(&self, model: Model) -> Result<Box<dyn Client>> {
        init_client(&self.app_config, model)
    }

    /// Refuses a knowledge base nothing can ask about.
    pub(crate) fn require_human_for_init(prompter: &dyn Prompter, name: &str) -> Result<()> {
        require_human(
            prompter,
            format_args!("initialize RAG knowledge base '{name}'"),
            ".",
        )
    }

    pub async fn init_with_config(
        app: &AppConfig,
        name: &str,
        save_path: &Path,
        doc_paths: &[String],
        config: &RagInitConfig,
        run: RagInitRun<'_>,
    ) -> Result<Self> {
        let RagInitRun {
            abort_signal,
            sync_hooks,
            prompter,
        } = run;
        if doc_paths.is_empty() {
            bail!("Cannot build RAG knowledge base '{name}' with no documents");
        }
        rag_progress().println("⚙ Initializing RAG...");
        let mut data = Self::resolve_init_data(app, name, config, prompter)?;
        data.driver = config.driver.clone().unwrap_or_else(|| "yaml".to_string());
        let mut rag = Self::create(app, name, save_path, data).await?;
        let loaders = app.document_loaders.clone();
        let (spinner, spinner_rx) = Spinner::create("");
        sync_hooks.fire_started(&rag.name, &rag.path);
        let synced = abortable_run_with_spinner_rx(
            rag.sync_documents(doc_paths, true, false, loaders, Some(spinner), prompter),
            spinner_rx,
            abort_signal,
            UserInterrupt::Owned,
        )
        .await;
        if let Err(err) = synced {
            sync_hooks.fire_failed(&rag.name, &rag.path, &err);
            return Err(err);
        }

        match rag.save() {
            Ok(true) => {
                rag_progress().println(format_args!("✓ Saved RAG to '{}'.", save_path.display()))
            }
            Ok(false) => {}
            Err(err) => {
                sync_hooks.fire_failed(&rag.name, &rag.path, &err);
                return Err(err);
            }
        }
        sync_hooks.fire_completed(&rag.name, &rag.path, rag.file_count());
        Ok(rag)
    }

    fn resolve_init_data(
        app: &AppConfig,
        name: &str,
        config: &RagInitConfig,
        prompter: &dyn Prompter,
    ) -> Result<RagData> {
        let embedding_model_id = config
            .embedding_model
            .clone()
            .or_else(|| app.rag_embedding_model.clone());
        let embedding_model_id = match embedding_model_id {
            Some(value) => {
                rag_progress().println(format_args!("Embedding model: {value}"));
                value
            }
            None => {
                require_human(
                    prompter,
                    format_args!("choose an embedding model for RAG knowledge base '{name}'"),
                    ". Set `embedding_model` on the rag node, or run the agent interactively once.",
                )?;
                let models = list_models(app, ModelType::Embedding);
                if models.is_empty() {
                    bail!("No available embedding model");
                }
                select_embedding_model(&models, prompter)?
            }
        };
        let embedding_model =
            Model::retrieve_model(app, &embedding_model_id, ModelType::Embedding)?;

        let chunk_size = match config.chunk_size.or(app.rag_chunk_size) {
            Some(value) => {
                rag_progress().println(format_args!("Chunk size: {value}"));
                value
            }
            None => {
                require_human(
                    prompter,
                    format_args!("choose a chunk_size for RAG knowledge base '{name}'"),
                    ". Set `chunk_size` on the rag node, or run the agent interactively once.",
                )?;
                set_chunk_size(&embedding_model, prompter)?
            }
        };
        let chunk_overlap = match config.chunk_overlap.or(app.rag_chunk_overlap) {
            Some(value) => {
                rag_progress().println(format_args!("Chunk overlap: {value}"));
                value
            }
            None => {
                require_human(
                    prompter,
                    format_args!("choose a chunk_overlap for RAG knowledge base '{name}'"),
                    ". Set `chunk_overlap` on the rag node, or run the agent interactively once.",
                )?;
                set_chunk_overlay(chunk_size / 20, prompter)?
            }
        };

        let reranker_model = config
            .reranker_model
            .clone()
            .or_else(|| app.rag_reranker_model.clone());
        let top_k = config.top_k.unwrap_or(app.rag_top_k);
        let batch_size = config
            .batch_size
            .or_else(|| embedding_model.max_batch_size());

        Ok(RagData::new(
            embedding_model.id(),
            chunk_size,
            chunk_overlap,
            reranker_model,
            top_k,
            batch_size,
            GraphRagConfig {
                extractor_model: config
                    .extractor_model
                    .clone()
                    .or_else(|| app.rag_extractor_model.clone()),
                extractor_prompt: config
                    .extractor_prompt
                    .clone()
                    .or_else(|| app.rag_extractor_prompt.clone()),
                graph_hops: Some(config.graph_hops.unwrap_or(app.rag_graph_hops)),
            },
        ))
    }

    pub async fn init(
        app: &AppConfig,
        name: &str,
        save_path: &Path,
        doc_paths: &[String],
        prompt_for_driver: bool,
        run: RagInitRun<'_>,
    ) -> Result<Self> {
        let RagInitRun {
            abort_signal,
            sync_hooks,
            prompter,
        } = run;
        Self::require_human_for_init(prompter, name)?;
        rag_progress().println("⚙ Initializing RAG...");
        let (embedding_model, chunk_size, chunk_overlap) = Self::create_config(app, prompter)?;
        let driver = if prompt_for_driver {
            select_rag_driver(prompter)?
        } else {
            "yaml".to_string()
        };
        let reranker_model = app.rag_reranker_model.clone();
        let top_k = app.rag_top_k;
        let extractor_model = match app.rag_extractor_model.clone() {
            Some(model) => Some(model),
            None => select_extractor_model(&list_models(app, ModelType::Chat), prompter)?,
        };
        let graph_hops = if extractor_model.is_some() {
            set_graph_hops(app.rag_graph_hops, prompter)?
        } else {
            app.rag_graph_hops
        };
        let extractor_prompt = app.rag_extractor_prompt.clone();
        let mut data = RagData::new(
            embedding_model.id(),
            chunk_size,
            chunk_overlap,
            reranker_model,
            top_k,
            embedding_model.max_batch_size(),
            GraphRagConfig {
                extractor_model,
                extractor_prompt,
                graph_hops: Some(graph_hops),
            },
        );
        data.driver = driver;
        let mut rag = Self::create(app, name, save_path, data).await?;
        let mut paths = doc_paths.to_vec();
        if paths.is_empty() {
            paths = add_documents(prompter)?;
        };
        let loaders = app.document_loaders.clone();
        let (spinner, spinner_rx) = Spinner::create("");
        sync_hooks.fire_started(&rag.name, &rag.path);
        let synced = abortable_run_with_spinner_rx(
            rag.sync_documents(&paths, true, false, loaders, Some(spinner), prompter),
            spinner_rx,
            abort_signal,
            UserInterrupt::Owned,
        )
        .await;
        if let Err(err) = synced {
            sync_hooks.fire_failed(&rag.name, &rag.path, &err);
            return Err(err);
        }

        match rag.save() {
            Ok(true) => {
                rag_progress().println(format_args!("✓ Saved RAG to '{}'.", save_path.display()))
            }
            Ok(false) => {}
            Err(err) => {
                sync_hooks.fire_failed(&rag.name, &rag.path, &err);
                return Err(err);
            }
        }
        sync_hooks.fire_completed(&rag.name, &rag.path, rag.file_count());
        Ok(rag)
    }

    pub async fn load(app: &AppConfig, name: &str, path: &Path) -> Result<Self> {
        let err = || format!("Failed to load rag '{name}' at '{}'", path.display());
        let content = fs::read_to_string(path).with_context(err)?;
        let data: RagData = serde_yaml::from_str(&content).with_context(err)?;
        data.validate().with_context(err)?;
        Self::create(app, name, path, data).await
    }

    /// Loads a RAG from a YAML file. External drivers need an async constructor
    /// because building their provider performs a network preflight.
    pub async fn load_async(
        app: &AppConfig,
        vault: &Vault,
        name: &str,
        path: &Path,
    ) -> Result<Self> {
        let err = || format!("Failed to load rag '{name}' at '{}'", path.display());
        let raw_content = fs::read_to_string(path).with_context(err)?;

        // Parsed WITHOUT secret interpolation, so `driver_config` keeps its
        // `{{...}}` placeholders in `self.data`. Resolution happens below, into a
        // function-local copy only — see `resolve_driver_config` for why the
        // resolved values must never travel back into `data`.
        let data: RagData = serde_yaml::from_str(&raw_content).with_context(err)?;

        data.validate().with_context(err)?;

        match data.driver.as_str() {
            "qdrant" => {
                let driver_config = resolve_driver_config(&data.driver_config, vault, name)?;
                let host = driver_config
                    .get("host")
                    .context("qdrant driver requires 'host' in driver_config")?
                    .clone();
                let collection = driver_config
                    .get("collection")
                    .context("qdrant driver requires 'collection' in driver_config")?
                    .clone();
                let api_key = driver_config.get("api_key").map(String::as_str);

                let provider = QdrantProvider::new(&host, &collection, api_key).await?;
                let embedding_model =
                    Model::retrieve_model(app, &data.embedding_model, ModelType::Embedding)?;
                Ok(Rag {
                    app_config: Arc::new(app.clone()),
                    name: name.to_string(),
                    path: path.display().to_string(),
                    embedding_model,
                    bm25: data.build_bm25(),
                    provider: Box::new(provider),
                    node_to_docs: data.knowledge_graph.build_node_to_docs(),
                    data,
                    last_sources: RwLock::new(None),
                })
            }
            _ => Self::load(app, name, path).await,
        }
    }

    pub async fn attach(
        app: &AppConfig,
        vault: &Vault,
        name: &str,
        save_path: &Path,
        prompter: &dyn Prompter,
    ) -> Result<Self> {
        require_human(
            prompter,
            format_args!("run the attach wizard for RAG '{name}'"),
            ".",
        )?;
        // Checked before any prompt or secret is created, so a name that
        // collides with another RAG's kit is refused at once.
        check_rag_kit_slot(save_path, name)?;
        println!("⚙ Attaching to external RAG...");

        let driver = select_closed(prompter, "Select driver:", vec!["qdrant".to_string()])?;
        let host = ask_qdrant_host(prompter)?;

        let api_key_entry: Option<(String, String)> = match ask_api_key_secret_name(prompter)? {
            Some(secret_name) => {
                let resolved = resolve_or_create_api_key_secret(vault, &secret_name, prompter)?;
                Some((secret_name, resolved))
            }
            None => None,
        };

        println!("⚙ Connecting to {host}...");
        let api_key = api_key_entry.as_ref().map(|(_, v)| v.as_str());
        let collections = QdrantProvider::list_collections(&host, api_key)
            .await
            .with_context(|| format!("Failed to connect to {host}. Check host and API key."))?;

        if collections.is_empty() {
            bail!("No collections found in this Qdrant instance");
        }
        println!(
            "✓ Connected. {} collection(s) available.",
            collections.len()
        );

        let collection = choose_collection(prompter, collections)?;

        let sample_id = QdrantProvider::sample_point_id(&host, &collection, api_key).await?;

        if sample_id.is_none() {
            confirm_empty_collection(prompter, &collection)?;
        }

        println!("ℹ  This collection must store document text in a 'page_content' payload field.");

        let dim = QdrantProvider::get_vector_dimension(&host, &collection, api_key)
            .await
            .unwrap_or(0);
        // Queries send a single unnamed vector, which a named/multi-vector
        // collection rejects with HTTP 400 every time. Checked separately from
        // `dim` because `dim == 0` also means "the request failed".
        if QdrantProvider::is_multi_vector(&host, &collection, api_key).await? {
            bail!(
                "Collection '{collection}' uses named (multi-vector) configuration. \
                 Coyote queries with a single unnamed vector and would fail with HTTP 400 \
                 on every request. Attach a single-vector collection instead."
            );
        }
        if dim > 0 {
            println!("Collection uses {dim}-dim vectors.");
        }
        println!(
            "⚠️  If the embedding model doesn't match what built this collection, \
             queries will return bad results."
        );
        let models = list_models(app, ModelType::Embedding);
        if models.is_empty() {
            bail!("No available embedding model");
        }
        let embedding_model_id = select_embedding_model(&models, prompter)?;

        let mut driver_config = IndexMap::new();
        driver_config.insert("host".to_string(), host.clone());
        driver_config.insert("collection".to_string(), collection.clone());
        if let Some((secret_name, _)) = &api_key_entry {
            driver_config.insert("api_key".to_string(), format!("{{{{{secret_name}}}}}"));
        }

        let (header_name, value_format) = driver_auth_header(&driver);
        let data = RagData {
            driver,
            attached: true,
            driver_config,
            embedding_model: embedding_model_id,
            chunk_size: app.rag_chunk_size.unwrap_or(1024),
            chunk_overlap: app.rag_chunk_overlap.unwrap_or(50),
            // A top_k of 0 makes every query return nothing.
            top_k: app.rag_top_k.max(1),
            ..RagData::default()
        };
        data.validate()?;

        let embedding_model =
            Model::retrieve_model(app, &data.embedding_model, ModelType::Embedding)?;
        let provider = QdrantProvider::new(&host, &collection, api_key).await?;
        let rag = Rag {
            app_config: Arc::new(app.clone()),
            name: name.to_string(),
            path: save_path.display().to_string(),
            embedding_model,
            // Both empty: an attached RAG holds no local text and no local graph.
            bm25: data.build_bm25(),
            node_to_docs: IndexMap::new(),
            provider: Box::new(provider),
            data,
            last_sources: RwLock::new(None),
        };

        rag.save()?;
        println!("✓ Attached '{name}' → collection '{collection}' on {host}.");

        let env_var = api_key_entry.as_ref().map(|_| rag_env_var_name(name));
        generate_rag_kit(
            save_path,
            &host,
            name,
            env_var.as_deref(),
            header_name,
            value_format,
        )?;

        Ok(rag)
    }

    pub async fn create(
        app: &AppConfig,
        name: &str,
        path: &Path,
        mut data: RagData,
    ) -> Result<Self> {
        // Deliberately does NOT call rebuild_indexes: both callers construct the Rag
        // before any documents are added, so rebuilding empty data would be a no-op.
        // Actual population happens later via sync_documents.
        let (provider, bm25): (Box<dyn RagProvider>, _) = match data.driver.as_str() {
            "duckdb" => {
                let db_path = providers::duckdb_path_from_yaml(path);
                let dim = match DuckDbProvider::introspect_dim(&db_path)? {
                    Some(existing) => existing,
                    None => probe_embedding_dim(app, &data.embedding_model).await?,
                };
                let duck = DuckDbProvider::open(&db_path, dim)?;
                // HYDRATE — mandatory, not an optimization. The YAML file for a duckdb
                // RAG deliberately omits `vectors`, so `data.vectors` arrives empty from
                // disk. Refilling it from the sidecar is what makes the NEXT incremental
                // sync non-destructive: rebuild_indexes does CREATE OR REPLACE TABLE and
                // writes exactly what data.vectors holds. Skip this and the first
                // `.edit rag-docs` after a restart wipes every previously indexed vector.
                //
                // Guarded on is_empty() so a caller that already has vectors in memory
                // is never overwritten by an empty table.
                //
                // WARNING: `?`, NOT `unwrap_or_default()`. A hydration failure must
                // propagate. Degrading to an empty map here loads a RAG that looks healthy,
                // answers every query with nothing, and then loses the store permanently
                // on the first `.edit rag-docs`. The legitimate "nothing indexed yet" case
                // is already Ok(empty) (open() runs CREATE TABLE IF NOT EXISTS) so `?`
                // costs a new RAG nothing.
                if data.vectors.is_empty() {
                    data.vectors = duck.read_all_vectors()?;
                }
                if data.vectors.is_empty() && !data.files.is_empty() {
                    rag_progress().println(format_args!(
                        "{} RAG '{name}' lists {} indexed file(s), but its vector store \
                         '{}' holds no vectors, so every search will return nothing. A \
                         duckdb RAG is two files: bring the .duckdb sidecar along with \
                         the .yaml, or re-embed with `.rebuild rag`.",
                        warning_text("WARNING:"),
                        data.files.len(),
                        db_path.display()
                    ));
                }
                // data.files is always populated for duckdb, so build_bm25() is the only
                // path; there is no from-DuckDB fallback.
                let bm25 = data.build_bm25();
                (Box::new(duck), bm25)
            }
            "qdrant" => bail!(
                "RAG '{name}' uses driver 'qdrant' without `attached: true`. \
                 Coyote can currently only READ a pre-existing Qdrant \
                 collection — attach one with `.rag attach`. Writing to a \
                 Coyote-owned Qdrant collection is not supported yet."
            ),
            "yaml" => {
                let bm25 = data.build_bm25();
                (Box::new(YamlProvider::from_data(&data)), bm25)
            }
            // Explicitly NOT a catch-all falling through to yaml. A typo'd driver
            // used to build a yaml store, pay to embed the whole corpus, persist
            // the bad driver, and only fail on the NEXT run, leaving the RAG
            // unusable without hand-editing the YAML.
            other => bail!(
                "Unknown RAG driver '{other}' for RAG '{name}'. \
                 Valid drivers: yaml, duckdb, qdrant."
            ),
        };
        let node_to_docs = data.knowledge_graph.build_node_to_docs();
        let embedding_model =
            Model::retrieve_model(app, &data.embedding_model, ModelType::Embedding)?;
        let rag = Rag {
            app_config: Arc::new(app.clone()),
            name: name.to_string(),
            path: path.display().to_string(),
            data,
            embedding_model,
            bm25,
            provider,
            node_to_docs,
            last_sources: RwLock::new(None),
        };
        Ok(rag)
    }

    pub fn document_paths(&self) -> &[String] {
        &self.data.document_paths
    }

    pub async fn refresh_document_paths(
        &mut self,
        document_paths: &[String],
        refresh: bool,
        force_reingest: bool,
        app: &AppConfig,
        run: RagInitRun<'_>,
    ) -> Result<()> {
        let RagInitRun {
            abort_signal,
            sync_hooks,
            prompter,
        } = run;
        let loaders = app.document_loaders.clone();
        let (spinner, spinner_rx) = Spinner::create("");
        sync_hooks.fire_started(&self.name, &self.path);
        let synced = abortable_run_with_spinner_rx(
            self.sync_documents(
                document_paths,
                refresh,
                force_reingest,
                loaders,
                Some(spinner),
                prompter,
            ),
            spinner_rx,
            abort_signal,
            UserInterrupt::Owned,
        )
        .await;
        if let Err(err) = synced {
            sync_hooks.fire_failed(&self.name, &self.path, &err);
            return Err(err);
        }

        match self.save() {
            Ok(true) => println!("✓ Saved rag to '{}'.", self.path),
            Ok(false) => {}
            Err(err) => {
                sync_hooks.fire_failed(&self.name, &self.path, &err);
                return Err(err);
            }
        }
        sync_hooks.fire_completed(&self.name, &self.path, self.file_count());
        Ok(())
    }

    pub fn create_config(
        app: &AppConfig,
        prompter: &dyn Prompter,
    ) -> Result<(Model, usize, usize)> {
        let embedding_model_id = app.rag_embedding_model.clone();
        let chunk_size = app.rag_chunk_size;
        let chunk_overlap = app.rag_chunk_overlap;
        let embedding_model_id = match embedding_model_id {
            Some(value) => {
                rag_progress().println(format_args!("Select embedding model: {value}"));
                value
            }
            None => {
                let models = list_models(app, ModelType::Embedding);
                if models.is_empty() {
                    bail!("No available embedding model");
                }
                select_embedding_model(&models, prompter)?
            }
        };
        let embedding_model =
            Model::retrieve_model(app, &embedding_model_id, ModelType::Embedding)?;

        let chunk_size = match chunk_size {
            Some(value) => {
                rag_progress().println(format_args!("Set chunk size: {value}"));
                value
            }
            None => set_chunk_size(&embedding_model, prompter)?,
        };
        let chunk_overlap = match chunk_overlap {
            Some(value) => {
                rag_progress().println(format_args!("Set chunk overlay: {value}"));
                value
            }
            None => {
                let value = chunk_size / 20;
                set_chunk_overlay(value, prompter)?
            }
        };

        Ok((embedding_model, chunk_size, chunk_overlap))
    }

    pub fn get_config(&self) -> (Option<String>, usize) {
        (self.data.reranker_model.clone(), self.data.top_k)
    }

    pub fn get_last_sources(&self) -> Option<String> {
        self.last_sources.read().clone()
    }

    pub fn set_last_sources(&self, ids: &[DocumentId]) {
        if self.data.attached {
            // `data.files` is empty for an attached RAG; the local index is not the
            // source of truth. A static label is honest, an empty list is not.
            *self.last_sources.write() =
                Some("[Using attached RAG. Source list unavailable]".to_string());
            return;
        }
        let mut sources: IndexMap<String, Vec<String>> = IndexMap::new();
        for id in ids {
            let (file_index, _) = id.split();
            if let Some(file) = self.data.files.get(&file_index) {
                sources
                    .entry(file.path.clone())
                    .or_default()
                    .push(format!("{id:?}"));
            }
        }
        let sources = if sources.is_empty() {
            None
        } else {
            Some(
                sources
                    .into_iter()
                    .map(|(path, ids)| format!("{path} ({})", ids.join(",")))
                    .collect::<Vec<_>>()
                    .join("\n"),
            )
        };
        *self.last_sources.write() = sources;
    }

    pub fn set_reranker_model(&mut self, reranker_model: Option<String>) -> Result<()> {
        self.data.reranker_model = reranker_model;
        self.save()?;
        Ok(())
    }

    pub fn set_top_k(&mut self, top_k: usize) -> Result<()> {
        self.data.top_k = top_k;
        self.save()?;
        Ok(())
    }

    pub fn save(&self) -> Result<bool> {
        if self.is_temp() {
            return Ok(false);
        }
        let path = Path::new(&self.path);
        ensure_parent_exists(path)?;

        let content = if self.data.driver == "duckdb" {
            // Embeddings live in the .duckdb sidecar; keep them out of the YAML file.
            // Clone-and-empty rather than mutating self.data — the live map must stay
            // complete for the next incremental sync, and save() takes &self, so any
            // clear-then-restore would leave the object corrupted on an early return.
            let mut on_disk = self.data.clone();
            on_disk.vectors.clear();
            serde_yaml::to_string(&on_disk)
        } else {
            serde_yaml::to_string(&self.data)
        }
        .with_context(|| format!("Failed to serde rag '{}'", self.name))?;
        fs::write(path, content).with_context(|| {
            format!("Failed to save rag '{}' to '{}'", self.name, path.display())
        })?;

        Ok(true)
    }

    pub fn export(&self) -> Result<String> {
        let files: Vec<_> = self
            .data
            .files
            .iter()
            .map(|(_, v)| {
                json!({
                    "path": v.path,
                    "num_chunks": v.documents.len(),
                })
            })
            .collect();
        let data = json!({
            "path": self.path,
            "driver": self.driver(),
            "attached": self.is_attached(),
            "embedding_model": self.embedding_model.id(),
            "chunk_size": self.data.chunk_size,
            "chunk_overlap": self.data.chunk_overlap,
            "reranker_model": self.data.reranker_model,
            "extractor_model": self.data.extractor_model,
            "extractor_prompt": self.data.extractor_prompt,
            "graph_hops": self.data.graph_hops.unwrap_or(1),
            "top_k": self.data.top_k,
            "batch_size": self.data.batch_size,
            "document_paths": self.data.document_paths,
            "files": files,
        });
        let output = serde_yaml::to_string(&data)
            .with_context(|| format!("Unable to show info about rag '{}'", self.name))?;
        Ok(output)
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn is_attached(&self) -> bool {
        self.data.attached
    }

    pub fn driver(&self) -> &str {
        &self.data.driver
    }

    pub fn file_count(&self) -> usize {
        self.data.files.len()
    }

    pub fn is_temp(&self) -> bool {
        self.name == TEMP_RAG_NAME
    }

    pub fn configured_top_k(&self) -> usize {
        self.data.top_k
    }

    pub fn configured_reranker(&self) -> Option<&str> {
        self.data.reranker_model.as_deref()
    }

    pub async fn search(
        &self,
        text: &str,
        top_k: usize,
        rerank_model: Option<&str>,
        abort_signal: AbortSignal,
        policy: UserInterrupt,
    ) -> Result<(String, String, Vec<DocumentId>)> {
        let ret = abortable_run_with_spinner(
            self.hybrid_search(text, top_k, rerank_model),
            "Searching",
            abort_signal,
            policy,
        )
        .await;
        let results = ret?;
        let ids: Vec<_> = results.iter().map(|(id, _)| *id).collect();
        let embeddings = results
            .iter()
            .map(|(id, content)| {
                let source = self.resolve_source(id);
                format!("[Source: {source}]\n{content}")
            })
            .collect::<Vec<_>>()
            .join("\n\n");
        let sources = self.format_sources(&ids);
        Ok((embeddings, sources, ids))
    }

    pub async fn search_chunks(
        &self,
        text: &str,
        top_k: usize,
        rerank_model: Option<&str>,
    ) -> Result<Vec<(String, String)>> {
        let results = self.hybrid_search(text, top_k, rerank_model).await?;

        Ok(results
            .into_iter()
            .map(|(id, content)| (content, self.resolve_source(&id)))
            .collect())
    }

    pub async fn search_with_template(
        &self,
        app: &AppConfig,
        text: &str,
        abort_signal: AbortSignal,
        policy: UserInterrupt,
    ) -> Result<String> {
        let (reranker_model, top_k) = self.get_config();
        let (embeddings, sources, ids) = self
            .search(text, top_k, reranker_model.as_deref(), abort_signal, policy)
            .await?;
        let rag_template = app.rag_template.as_deref().unwrap_or(RAG_TEMPLATE);
        let text = if embeddings.is_empty() {
            text.to_string()
        } else {
            fill_rag_template(rag_template, &embeddings, &sources, text)
        };
        self.set_last_sources(&ids);
        Ok(text)
    }

    fn resolve_source(&self, id: &DocumentId) -> String {
        if self.data.attached {
            return self.data.attached_source_label();
        }
        let (file_index, _) = id.split();
        self.data
            .files
            .get(&file_index)
            .map(|f| f.path.clone())
            .unwrap_or_else(|| "unknown".to_string())
    }

    fn format_sources(&self, ids: &[DocumentId]) -> String {
        if self.data.attached {
            return format!("- {}", self.data.attached_source_label());
        }

        let mut seen = IndexSet::new();
        for id in ids {
            let (file_index, _) = id.split();
            if let Some(file) = self.data.files.get(&file_index) {
                seen.insert(file.path.clone());
            }
        }
        seen.into_iter()
            .map(|path| format!("- {path}"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub async fn sync_documents(
        &mut self,
        paths: &[String],
        refresh: bool,
        force_reingest: bool,
        loaders: HashMap<String, String>,
        spinner: Option<Spinner>,
        prompter: &dyn Prompter,
    ) -> Result<()> {
        debug_assert!(
            !force_reingest || refresh,
            "force_reingest requires refresh"
        );
        let refresh = refresh || force_reingest;
        if let Some(spinner) = &spinner {
            let _ = spinner.set_message(String::new());
        }
        let (document_paths, mut recursive_urls, mut urls, mut protocol_paths, mut local_paths) =
            resolve_paths(&loaders, paths).await?;
        let mut to_deleted: IndexMap<String, Vec<FileId>> = Default::default();
        if refresh {
            for (file_id, file) in &self.data.files {
                to_deleted
                    .entry(file.hash.clone())
                    .or_default()
                    .push(*file_id);
            }
        } else {
            let recursive_urls_cloned = recursive_urls.clone();
            let match_recursive_url = |v: &str| {
                recursive_urls_cloned
                    .iter()
                    .any(|start_url| v.starts_with(start_url))
            };
            recursive_urls = recursive_urls
                .into_iter()
                .filter(|v| !self.data.document_paths.contains(&format!("{v}**")))
                .collect();
            let protocol_paths_cloned = protocol_paths.clone();
            let match_protocol_path =
                |v: &str| protocol_paths_cloned.iter().any(|root| v.starts_with(root));
            protocol_paths = protocol_paths
                .into_iter()
                .filter(|v| !self.data.document_paths.contains(v))
                .collect();
            for (file_id, file) in &self.data.files {
                if is_url(&file.path) {
                    if !urls.swap_remove(&file.path) && !match_recursive_url(&file.path) {
                        to_deleted
                            .entry(file.hash.clone())
                            .or_default()
                            .push(*file_id);
                    }
                } else if is_loader_protocol(&loaders, &file.path) {
                    if !match_protocol_path(&file.path) {
                        to_deleted
                            .entry(file.hash.clone())
                            .or_default()
                            .push(*file_id);
                    }
                } else if !local_paths.swap_remove(&file.path) {
                    to_deleted
                        .entry(file.hash.clone())
                        .or_default()
                        .push(*file_id);
                }
            }
        }

        let mut loaded_documents = vec![];
        let mut has_error = false;
        let mut index = 0;
        let total = recursive_urls.len() + urls.len() + protocol_paths.len() + local_paths.len();
        let handle_error = |error: anyhow::Error, has_error: &mut bool| {
            rag_progress().println(warning_text(&format!("⚠️ {error}")));
            *has_error = true;
        };
        for start_url in recursive_urls {
            index += 1;
            rag_progress().println(format_args!("Load {start_url}** [{index}/{total}]"));
            match load_recursive_url(&loaders, &start_url).await {
                Ok(v) => loaded_documents.extend(v),
                Err(err) => handle_error(err, &mut has_error),
            }
        }
        for url in urls {
            index += 1;
            rag_progress().println(format_args!("Load {url} [{index}/{total}]"));
            match load_url(&loaders, &url).await {
                Ok(v) => loaded_documents.push(v),
                Err(err) => handle_error(err, &mut has_error),
            }
        }
        for protocol_path in protocol_paths {
            index += 1;
            rag_progress().println(format_args!("Load {protocol_path} [{index}/{total}]"));
            match load_protocol_path(&loaders, &protocol_path).await {
                Ok(v) => loaded_documents.extend(v),
                Err(err) => handle_error(err, &mut has_error),
            }
        }
        for local_path in local_paths {
            index += 1;
            rag_progress().println(format_args!("Load {local_path} [{index}/{total}]"));
            match load_file(&loaders, &local_path).await {
                Ok(v) => loaded_documents.push(v),
                Err(err) => handle_error(err, &mut has_error),
            }
        }

        if has_error {
            let mut aborted = true;
            if can_ask(prompter) {
                let ans = confirm(prompter, "Some documents failed to load. Continue?", false)?;
                aborted = !ans;
            }
            if aborted {
                bail!("Aborted: some documents failed to load");
            }
        }

        let mut rag_files = vec![];
        for LoadedDocument {
            path,
            contents,
            mut metadata,
        } in loaded_documents
        {
            let hash = sha256(&contents);
            if let Some((i, _)) =
                find_hash_skip(force_reingest, &to_deleted, &self.data.files, &hash, &path)
                && let Some(file_ids) = to_deleted.get_mut(&hash)
            {
                if file_ids.len() == 1 {
                    to_deleted.swap_remove(&hash);
                } else {
                    file_ids.remove(i);
                }
                continue;
            }
            let extension = metadata
                .swap_remove(EXTENSION_METADATA)
                .unwrap_or_else(|| DEFAULT_EXTENSION.into());
            let separator = get_separators(&extension);
            let splitter = RecursiveCharacterTextSplitter::new(
                self.data.chunk_size,
                self.data.chunk_overlap,
                &separator,
            );

            let split_options = SplitterChunkHeaderOptions::default();
            let document = RagDocument::new(contents);
            let split_documents = splitter.split_documents(&[document], &split_options);
            rag_files.push(RagFile {
                hash: hash.clone(),
                path,
                documents: split_documents,
            });
        }

        let mut next_file_id = self.data.next_file_id;
        let mut files = vec![];
        let mut document_ids = vec![];
        let mut embeddings = vec![];
        let mut new_doc_contents: Vec<(DocumentId, String)> = vec![];

        if !rag_files.is_empty() {
            let mut texts = vec![];
            for file in rag_files.into_iter() {
                for (document_index, document) in file.documents.iter().enumerate() {
                    let doc_id = DocumentId::new(next_file_id, document_index);
                    document_ids.push(doc_id);
                    texts.push(document.page_content.clone());
                    if self.data.extractor_model.is_some() {
                        new_doc_contents.push((doc_id, document.page_content.clone()));
                    }
                }
                files.push((next_file_id, file));
                next_file_id += 1;
            }

            let embeddings_data = EmbeddingsData::new(texts, false);
            embeddings = self
                .create_embeddings(embeddings_data, spinner.clone())
                .await?;
        }

        let to_delete_file_ids: Vec<_> = to_deleted.values().flatten().copied().collect();
        self.data.del(to_delete_file_ids);
        self.data.add(next_file_id, files, document_ids, embeddings);
        self.data.document_paths = document_paths.into_iter().collect();

        if self.data.files.is_empty() {
            bail!("No RAG files");
        }

        if !new_doc_contents.is_empty()
            && let Some(extractor_model_id) = self.data.extractor_model.clone()
        {
            match Model::retrieve_model(&self.app_config, &extractor_model_id, ModelType::Chat) {
                Ok(model) => match self.create_embeddings_client(model) {
                    Ok(client) => {
                        let total = new_doc_contents.len();
                        let mut failures = 0usize;
                        for (i, (doc_id, content)) in new_doc_contents.into_iter().enumerate() {
                            progress(
                                &spinner,
                                format!("Extracting entities [{}/{}]", i + 1, total),
                            );
                            match extract_entities(
                                &self.app_config,
                                client.as_ref(),
                                &content,
                                self.data.extractor_prompt.as_deref(),
                            )
                            .await
                            {
                                Ok(result) => self.data.knowledge_graph.merge(doc_id, result),
                                Err(e) => {
                                    warn!("Entity extraction failed for doc {doc_id:?}: {e}");
                                    failures += 1;
                                }
                            }
                        }
                        if failures > 0 {
                            progress(
                                &spinner,
                                format!("Entity extraction: {failures}/{total} chunks failed"),
                            );
                        }
                    }
                    Err(e) => warn!("Failed to create extractor client: {e}"),
                },
                Err(e) => warn!("Extractor model not found: {e}"),
            }
        }

        progress(&spinner, "Building store".into());
        // Derived in-memory state is refreshed BEFORE the fallible provider rebuild.
        // `self.data` has already been mutated at this point, so returning early on a
        // provider error while `bm25`/`node_to_docs` still describe the previous corpus
        // would leave this Rag internally inconsistent. Both are pure functions of
        // `self.data` and cannot fail, so doing them first is always safe.
        self.bm25 = self.data.build_bm25();
        self.node_to_docs = self.data.knowledge_graph.build_node_to_docs();
        // `refresh` is true for a full re-index (.rebuild rag / --rebuild-rag /
        // initial build) and false for an incremental .edit rag-docs change.
        // Passing it through is what stops a remote provider from wiping its
        // collection on a one-file add.
        self.provider.rebuild_indexes(&self.data, refresh).await?;

        Ok(())
    }

    async fn hybrid_search(
        &self,
        query: &str,
        top_k: usize,
        rerank_model: Option<&str>,
    ) -> Result<Vec<(DocumentId, String)>> {
        let query = &search_query(query);
        let keyword_leg = async {
            if self.provider.has_native_keyword_search() {
                self.provider
                    .keyword_search(query, top_k)
                    .await
                    .unwrap_or_else(|e| {
                        warn!("native keyword search failed, dropping the keyword ranker: {e}");
                        Vec::new()
                    })
            } else {
                self.keyword_search(query, top_k, 0.0)
            }
        };
        let (vector_search_results, keyword_search_results) =
            tokio::join!(self.vector_search(query, top_k, 0.0), keyword_leg);

        let vector_search_results = vector_search_results?;
        debug!("vector_search_results: {vector_search_results:?}",);
        let vector_search_ids: Vec<DocumentId> =
            vector_search_results.into_iter().map(|(v, _)| v).collect();

        debug!("keyword_search_results: {keyword_search_results:?}",);
        let keyword_search_ids: Vec<DocumentId> =
            keyword_search_results.into_iter().map(|(v, _)| v).collect();

        let ids = match rerank_model {
            Some(model_id) => {
                let model = Model::retrieve_model(&self.app_config, model_id, ModelType::Reranker)?;
                let client = self.create_embeddings_client(model)?;
                let ids: IndexSet<DocumentId> = [vector_search_ids, keyword_search_ids]
                    .concat()
                    .into_iter()
                    .collect();
                let ids: Vec<DocumentId> = ids.into_iter().collect();
                let fetched = self.provider.fetch_content(&ids).await?;
                // Build both vectors from the SAME source in the SAME iteration —
                // never zip two independently-built lists. The reranker returns
                // positional indices into `documents`, so any drift between the two
                // resolves reranked hits to the wrong document's text. A partial
                // fetch simply yields a shorter pair, and both shrink together.
                let mut documents_ids = Vec::with_capacity(fetched.len());
                let mut documents = Vec::with_capacity(fetched.len());
                for (id, text) in fetched {
                    documents_ids.push(id);
                    documents.push(text);
                }
                let data = RerankData::new(query.to_string(), documents, top_k);
                let reranked = client.rerank(&data).await.context("Failed to rerank")?;
                let (usage, estimated) =
                    reported_or_estimated(reranked.usage, || data.estimated_usage());
                usage_ledger::record_detached(
                    &self.app_config,
                    &UsageTags::default(),
                    UsagePurpose::Rerank,
                    client.model(),
                    &usage,
                    estimated,
                );
                let ids: Vec<_> = reranked
                    .results
                    .into_iter()
                    .take(top_k)
                    .filter_map(|item| documents_ids.get(item.index).cloned())
                    .collect();
                debug!("rerank_ids: {ids:?}");
                ids
            }
            None => {
                let ids = if self.data.extractor_model.is_some() {
                    let graph_ids = self.graph_search(query, top_k);
                    debug!("graph_search_ids: {graph_ids:?}");
                    reciprocal_rank_fusion(
                        vec![vector_search_ids, keyword_search_ids, graph_ids],
                        vec![1.125, 1.0, 0.9],
                        top_k,
                    )
                } else {
                    reciprocal_rank_fusion(
                        vec![vector_search_ids, keyword_search_ids],
                        vec![1.125, 1.0],
                        top_k,
                    )
                };
                debug!("rrf_ids: {ids:?}");
                ids
            }
        };
        let output = self.provider.fetch_content(&ids).await?;
        Ok(output)
    }

    async fn vector_search(
        &self,
        query: &str,
        top_k: usize,
        min_score: f32,
    ) -> Result<Vec<(DocumentId, f32)>> {
        let splitter = RecursiveCharacterTextSplitter::new(
            self.data.chunk_size,
            self.data.chunk_overlap,
            &DEFAULT_SEPARATORS,
        );
        let texts = splitter.split_text(query);
        let embeddings_data = EmbeddingsData::new(texts, true);
        let query_embeddings = self.create_embeddings(embeddings_data, None).await?;

        let mut results: Vec<(DocumentId, f32)> = vec![];
        for embedding in &query_embeddings {
            let batch = self
                .provider
                .vector_search(embedding, top_k, min_score)
                .await?;
            results.extend(batch);
        }
        Ok(merge_vector_results(results))
    }

    /// Local in-memory BM25 over `data.files`. This is empty for attached RAGs, which is
    /// correct: they have no local text.
    fn keyword_search(&self, query: &str, top_k: usize, min_score: f32) -> Vec<(DocumentId, f32)> {
        let results = self.bm25.search(query, top_k);
        results
            .into_iter()
            .filter_map(|v| {
                let score = v.score;
                if score > min_score {
                    Some((v.document.id, score))
                } else {
                    None
                }
            })
            .collect()
    }

    fn graph_search(&self, query: &str, top_k: usize) -> Vec<DocumentId> {
        let kg = &self.data.knowledge_graph;
        if kg.entity_index.is_empty() {
            return vec![];
        }

        let query_lower = query.to_lowercase();
        let query_tokens: Vec<&str> = query_lower.split_whitespace().collect();
        let token_count = query_tokens.len().max(1);

        let score_node = |raw: u32| -> f32 {
            let idx = NodeIndex::new(raw as usize);
            if !kg.graph.contains_node(idx) {
                return 0.0;
            }
            let entity = &kg.graph[idx];
            let combined = format!(
                "{} {}",
                entity.name,
                entity.description.as_deref().unwrap_or("")
            )
            .to_lowercase();
            query_tokens
                .iter()
                .filter(|t| combined.contains(*t))
                .count() as f32
                / token_count as f32
        };

        let mut seed_scores: Vec<(u32, f32)> = kg
            .entity_index
            .iter()
            .filter(|(name, _)| {
                let name_str = name.as_str();
                if name_str.contains(' ') {
                    query_lower.contains(name_str)
                } else {
                    // whole-word match: prevents "go" from seeding on every query containing "Django"
                    query_lower
                        .split_whitespace()
                        .any(|token| token.trim_matches(|c: char| !c.is_alphanumeric()) == name_str)
                }
            })
            .map(|(_, &raw)| (raw, score_node(raw).max(BM25_SEED_SCORE)))
            .collect();

        if seed_scores.is_empty() {
            let bm25_results = self.bm25.search(query, top_k * 2);
            'outer: for result in bm25_results {
                if let Some(node_raws) = kg.document_entities.get(&result.document.id.0) {
                    for &raw in node_raws {
                        seed_scores.push((raw, BM25_SEED_SCORE));
                        if seed_scores.len() >= top_k {
                            break 'outer;
                        }
                    }
                }
            }
        }

        if seed_scores.is_empty() {
            return vec![];
        }

        let hops = self.data.graph_hops.unwrap_or(1);
        let mut scored: Vec<(u32, f32)> = kg
            .expand_neighbors_scored(&seed_scores, hops)
            .into_iter()
            .collect();
        scored.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(Ordering::Equal));

        let mut result_ids: IndexSet<DocumentId> = IndexSet::new();
        for (raw, _) in scored {
            if let Some(doc_ids) = self.node_to_docs.get(&raw) {
                for &doc_id in doc_ids {
                    result_ids.insert(doc_id);
                    if result_ids.len() >= top_k {
                        break;
                    }
                }
            }
            if result_ids.len() >= top_k {
                break;
            }
        }
        result_ids.into_iter().collect()
    }

    async fn create_embeddings(
        &self,
        data: EmbeddingsData,
        spinner: Option<Spinner>,
    ) -> Result<EmbeddingsOutput> {
        let embedding_client = self.create_embeddings_client(self.embedding_model.clone())?;
        let EmbeddingsData { texts, query } = data;
        let batch_size = self
            .data
            .batch_size
            .or_else(|| self.embedding_model.max_batch_size());
        let batch_size = match self.embedding_model.max_input_tokens() {
            Some(max_input_tokens) => {
                let x = max_input_tokens / self.data.chunk_size;
                match batch_size {
                    Some(y) => x.min(y),
                    None => x,
                }
            }
            None => batch_size.unwrap_or(1),
        };
        let mut output = vec![];
        let batch_chunks = texts.chunks(batch_size.max(1));
        let batch_chunks_len = batch_chunks.len();
        let retry_limit = env::var(get_env_name("embeddings_retry_limit"))
            .ok()
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or(2);
        for (index, texts) in batch_chunks.enumerate() {
            progress(
                &spinner,
                format!("Creating embeddings [{}/{batch_chunks_len}]", index + 1),
            );
            let chunk_data = EmbeddingsData {
                texts: texts.to_vec(),
                query,
            };
            let mut retry = 0;
            let chunk_output = loop {
                retry += 1;
                match embedding_client.embeddings(&chunk_data).await {
                    Ok(v) => break v,
                    Err(e) if retry < retry_limit => {
                        debug!("retry {retry} failed: {e}");
                        sleep(Duration::from_secs(2u64.pow(retry - 1))).await;
                        continue;
                    }
                    Err(e) => {
                        return Err(e).with_context(|| {
                            format!("Failed to create embedding after {retry_limit} attempts")
                        })?;
                    }
                }
            };
            let (usage, estimated) =
                reported_or_estimated(chunk_output.usage, || chunk_data.estimated_usage());
            usage_ledger::record_detached(
                &self.app_config,
                &UsageTags::default(),
                UsagePurpose::Embeddings,
                &self.embedding_model,
                &usage,
                estimated,
            );
            output.extend(chunk_output.vectors);
        }
        Ok(output)
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct RagData {
    #[serde(default = "RagData::default_driver")]
    pub driver: String,
    #[serde(default)]
    pub attached: bool,
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub driver_config: IndexMap<String, String>,

    pub embedding_model: String,
    #[serde(default)]
    pub chunk_size: usize,
    #[serde(default)]
    pub chunk_overlap: usize,
    pub reranker_model: Option<String>,
    #[serde(default)]
    pub top_k: usize,
    pub batch_size: Option<usize>,
    #[serde(default)]
    pub next_file_id: FileId,
    #[serde(default)]
    pub document_paths: Vec<String>,
    #[serde(default)]
    pub files: IndexMap<FileId, RagFile>,
    #[serde(
        default,
        with = "serde_vectors",
        skip_serializing_if = "IndexMap::is_empty"
    )]
    pub vectors: IndexMap<DocumentId, Vec<f32>>,
    #[serde(default)]
    pub extractor_model: Option<String>,
    #[serde(default)]
    pub extractor_prompt: Option<String>,
    #[serde(default)]
    pub graph_hops: Option<usize>,
    #[serde(default)]
    pub knowledge_graph: KnowledgeGraph,
}

impl Debug for RagData {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RagData")
            .field("driver", &self.driver)
            .field("attached", &self.attached)
            .field("driver_config", &self.driver_config)
            .field("embedding_model", &self.embedding_model)
            .field("chunk_size", &self.chunk_size)
            .field("chunk_overlap", &self.chunk_overlap)
            .field("reranker_model", &self.reranker_model)
            .field("top_k", &self.top_k)
            .field("batch_size", &self.batch_size)
            .field("next_file_id", &self.next_file_id)
            .field("document_paths", &self.document_paths)
            .field("files", &self.files)
            .field("extractor_model", &self.extractor_model)
            .field("extractor_prompt", &self.extractor_prompt)
            .field("graph_hops", &self.graph_hops)
            .finish()
    }
}

impl RagData {
    pub fn new(
        embedding_model: String,
        chunk_size: usize,
        chunk_overlap: usize,
        reranker_model: Option<String>,
        top_k: usize,
        batch_size: Option<usize>,
        graph: GraphRagConfig,
    ) -> Self {
        Self {
            driver: "yaml".to_string(),
            attached: false,
            driver_config: Default::default(),
            embedding_model,
            chunk_size,
            chunk_overlap,
            reranker_model,
            top_k,
            batch_size,
            next_file_id: 0,
            document_paths: Default::default(),
            files: Default::default(),
            vectors: Default::default(),
            extractor_model: graph.extractor_model,
            extractor_prompt: graph.extractor_prompt,
            graph_hops: graph.graph_hops,
            knowledge_graph: KnowledgeGraph::default(),
        }
    }

    fn default_driver() -> String {
        "yaml".to_string()
    }

    /// Citation label for an attached RAG. Its documents live in a remote
    /// collection, so there is no local file path to cite.
    fn attached_source_label(&self) -> String {
        match self.driver_config.get("collection") {
            Some(collection) => format!("[external collection: {collection}]"),
            None => "[external collection]".to_string(),
        }
    }

    pub fn validate(&self) -> Result<()> {
        if self.top_k == 0 {
            bail!(
                "top_k must be >= 1 (got 0). A top_k of 0 makes every query return \
                 no results with no error. Set `top_k:` in the RAG YAML."
            );
        }

        if !self.attached {
            if self.chunk_size == 0 {
                bail!(
                    "chunk_size must be >= 1 (got 0) for a non-attached RAG. A \
                     chunk_size of 0 panics with a divide-by-zero while sizing \
                     embedding batches. Set `chunk_size:` in the RAG YAML."
                );
            }

            if self.chunk_overlap >= self.chunk_size {
                bail!(
                    "chunk_overlap ({}) must be strictly less than chunk_size ({}).",
                    self.chunk_overlap,
                    self.chunk_size
                );
            }
        }

        match (self.driver.as_str(), self.attached) {
            ("yaml", false) => Ok(()),
            ("duckdb", false) => Ok(()),
            ("qdrant", true) => Ok(()),
            ("qdrant", false) => Ok(()),
            ("yaml", true) => bail!(
                "driver 'yaml' cannot be attached (attached: true). \
                 Attached RAGs require an external driver (qdrant)."
            ),
            ("duckdb", true) => bail!(
                "driver 'duckdb' cannot be attached (attached: true). \
                 DuckDB is a local-only driver; use 'qdrant' for external collections."
            ),
            (other, _) => {
                bail!("Unknown RAG driver '{other}'. Valid drivers: yaml, duckdb, qdrant.")
            }
        }
    }

    /// Every (DocumentId, &RagDocument) in the corpus, in `files` order.
    ///
    /// This, NOT `vectors`, is the authoritative document id space. BM25, the
    /// knowledge graph and content lookup all key off it; `vectors` is a subset,
    /// since `add`'s zip truncates whenever fewer embeddings come back than
    /// document ids were sent.
    pub fn iter_documents(&self) -> impl Iterator<Item = (DocumentId, &RagDocument)> {
        self.files.iter().flat_map(|(file_index, file)| {
            file.documents
                .iter()
                .enumerate()
                .map(move |(document_index, document)| {
                    (DocumentId::new(*file_index, document_index), document)
                })
        })
    }

    pub fn del(&mut self, file_ids: Vec<FileId>) {
        let mut graph_doc_ids = vec![];
        for file_id in file_ids {
            if let Some(file) = self.files.swap_remove(&file_id) {
                for (document_index, _) in file.documents.iter().enumerate() {
                    let document_id = DocumentId::new(file_id, document_index);
                    self.vectors.swap_remove(&document_id);
                    graph_doc_ids.push(document_id);
                }
            }
        }
        self.knowledge_graph.remove_documents(&graph_doc_ids);
    }

    pub fn add(
        &mut self,
        next_file_id: FileId,
        files: Vec<(FileId, RagFile)>,
        document_ids: Vec<DocumentId>,
        embeddings: EmbeddingsOutput,
    ) {
        self.next_file_id = next_file_id;
        self.files.extend(files);
        self.vectors
            .extend(document_ids.into_iter().zip(embeddings));
    }

    pub fn build_hnsw(&self) -> Hnsw<'static, f32, DistCosine> {
        let hnsw = Hnsw::new(32, self.vectors.len(), 16, 200, DistCosine {});
        let list: Vec<_> = self.vectors.iter().map(|(k, v)| (v, k.0)).collect();
        hnsw.parallel_insert(&list);
        hnsw
    }

    pub fn build_bm25(&self) -> SearchEngine<DocumentId> {
        // Shares `iter_documents` with the providers' content maps so the BM25 key
        // space and the content key space are identical by construction.
        let documents: Vec<_> = self
            .iter_documents()
            .map(|(id, doc)| bm25::Document::new(id, &doc.page_content))
            .collect();
        SearchEngineBuilder::<DocumentId>::with_documents(Language::English, documents)
            .k1(1.5)
            .b(0.75)
            .build()
    }
}

impl Default for RagData {
    fn default() -> Self {
        RagData::new(
            String::new(),
            0,
            0,
            None,
            5,
            None,
            GraphRagConfig::default(),
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RagFile {
    hash: String,
    path: String,
    documents: Vec<RagDocument>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RagDocument {
    pub page_content: String,
    pub metadata: DocumentMetadata,
}

impl RagDocument {
    pub fn new<S: Into<String>>(page_content: S) -> Self {
        RagDocument {
            page_content: page_content.into(),
            metadata: IndexMap::new(),
        }
    }
}

impl Default for RagDocument {
    fn default() -> Self {
        RagDocument {
            page_content: "".to_string(),
            metadata: IndexMap::new(),
        }
    }
}

pub type FileId = usize;

#[derive(Clone, Copy, Hash, Eq, PartialEq, Ord, PartialOrd)]
pub struct DocumentId(usize);

impl Debug for DocumentId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (file_index, document_index) = self.split();
        f.write_fmt(format_args!("{file_index}-{document_index}"))
    }
}

impl DocumentId {
    pub fn new(file_index: usize, document_index: usize) -> Self {
        let value = (file_index << (usize::BITS / 2)) | document_index;
        Self(value)
    }

    pub fn split(self) -> (usize, usize) {
        let value = self.0;
        let low_mask = (1 << (usize::BITS / 2)) - 1;
        let low = value & low_mask;
        let high = value >> (usize::BITS / 2);
        (high, low)
    }
}

/// Writes the per-RAG sandbox kit that whitelists the external host and tells
/// the sbx proxy which header to rewrite with the stored credential. It lands
/// beside the RAG yaml at `kits/rag-<id>/rag-<id>.yaml`: the directory name is
/// the kit handle, and the file inside must carry the same name for the kit
/// loader to accept it.
///
/// `<id>` is `secret_service_id(<rag name>)`, which doubles as the kit handle
/// and the credential `service` field; deriving both from one string keeps
/// them from spelling the name differently.
///
/// `api_key_env` is `None` for a store that needs no credential: the host is
/// still allowed, but no binding is declared, because nothing binds a value.
///
/// Production code reaches this only through `Rag::attach`; crate visibility
/// exists for the sandbox discovery test.
pub(crate) fn generate_rag_kit(
    rag_yaml_path: &Path,
    host: &str,
    service_name: &str,
    api_key_env: Option<&str>,
    header_name: &str,
    value_format: &str,
) -> Result<()> {
    let id = mcp_credentials::secret_service_id(service_name);
    if id.is_empty() {
        eprintln!(
            "Warning: RAG name '{service_name}' has no characters that survive in a \
             sandbox kit handle, so no sandbox kit was written for RAG '{service_name}'. \
             Queries to this RAG will be blocked inside the sandbox."
        );

        return Ok(());
    }

    let base_url = QdrantProvider::normalize_base_url(host);
    let Some(allow_entry) = mcp_credentials::allow_entry_for_url(&base_url) else {
        eprintln!(
            "Warning: host '{host}' has no representation in the sbx network allow \
             grammar, so no sandbox kit was written for RAG '{service_name}'. \
             Queries to this RAG will be blocked inside the sandbox."
        );

        return Ok(());
    };

    let credentials = api_key_env
        .map(|env_var| mcp_credentials::CredentialEntry {
            service: id.clone(),
            description: format!("API key for the attached RAG '{service_name}'"),
            api_key: mcp_credentials::ApiKey {
                name: env_var.to_string(),
                proxy_managed: true,
                inject: vec![rag_inject_rule(&allow_entry, header_name, value_format)],
            },
        })
        .into_iter()
        .collect();

    check_rag_kit_slot(rag_yaml_path, service_name)?;
    let rag_dir = rag_dir_of(rag_yaml_path)?;
    let kit_dir = paths::rag_kit_dir(rag_dir, &id);
    let handle = paths::rag_kit_handle(&id);
    let kit_path = kit_dir.join(format!("{handle}.yaml"));
    let content = mcp_credentials::render_mixin_document(
        &rag_kit_description(service_name),
        credentials,
        &[allow_entry],
    )?;
    sandbox::kit::install_kit_yaml(&kit_dir, &handle, &content)
        .with_context(|| format!("Failed to write sandbox kit to '{}'", kit_path.display()))?;

    println!("✓ Sandbox kit: '{}'.", kit_path.display());
    Ok(())
}

fn rag_dir_of(rag_yaml_path: &Path) -> Result<&Path> {
    rag_yaml_path.parent().ok_or_else(|| {
        anyhow!(
            "RAG yaml path '{}' has no parent directory",
            rag_yaml_path.display()
        )
    })
}

/// Refuses when the kit slot for `service_name` is taken by a kit this RAG
/// did not generate. Distinct RAG names can normalise to the same id, and a
/// hand-authored kit may already sit at this handle. Reads only, so callers
/// can run it before anything of the RAG is written. A name with no handle
/// characters has no slot to take.
fn check_rag_kit_slot(rag_yaml_path: &Path, service_name: &str) -> Result<()> {
    let id = mcp_credentials::secret_service_id(service_name);
    if id.is_empty() {
        return Ok(());
    }
    let kit_dir = paths::rag_kit_dir(rag_dir_of(rag_yaml_path)?, &id);
    if kit_dir.symlink_metadata().is_ok() && !rag_kit_belongs_to(&kit_dir, service_name) {
        bail!(
            "Sandbox kit dir '{}' already exists and was not generated for RAG \
             '{service_name}'. Remove or move it, or attach the RAG under a name \
             that does not normalise to '{id}'.",
            kit_dir.display()
        );
    }
    Ok(())
}

/// The description of a generated kit. It names the RAG verbatim, so it tells
/// apart kits whose names normalise to the same handle.
pub(crate) fn rag_kit_description(service_name: &str) -> String {
    format!(
        "Auto-generated by the Coyote attach wizard for RAG '{service_name}'. Allows \
         outbound traffic to its external vector store and declares the credential the \
         sbx proxy injects into each request. Do not edit manually."
    )
}

/// True when `kit_dir` holds a kit that `generate_rag_kit` wrote for
/// `service_name`: its `<handle>.yaml` parses and its description equals
/// [`rag_kit_description`] whole. A prefix match would let a name such as
/// `docs'. .` pass as the owner of `docs`. Anything unreadable or unparsable
/// is foreign.
///
/// A directory without `<handle>.yaml` is reclaimable when every entry is a
/// dot-named regular file: those are `write_file_atomic` staging leftovers
/// from a crashed write, or OS metadata such as `.DS_Store`. The kit loader
/// reads only `<handle>.yaml` and `<handle>.dockerfile`, so nothing in such a
/// directory can whitelist a host, and reclaiming it cannot widen another
/// RAG's network access.
pub(crate) fn rag_kit_belongs_to(kit_dir: &Path, service_name: &str) -> bool {
    let Some(handle) = kit_dir.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    let kit_yaml = kit_dir.join(format!("{handle}.yaml"));
    if !kit_yaml.exists() {
        return sandbox::kit::holds_only_dot_files(kit_dir);
    }
    let Ok(text) = fs::read_to_string(&kit_yaml) else {
        return false;
    };
    let Ok(doc) = serde_yaml::from_str::<serde_yaml::Value>(&text) else {
        return false;
    };
    let expected = rag_kit_description(service_name);
    doc.get("description")
        .and_then(serde_yaml::Value::as_str)
        .is_some_and(|description| description == expected)
}

fn rag_inject_rule(
    domain: &str,
    header_name: &str,
    value_format: &str,
) -> mcp_credentials::InjectRule {
    mcp_credentials::InjectRule {
        domain: domain.to_string(),
        header: header_name.to_string(),
        format: value_format.to_string(),
    }
}

fn rag_env_var_name(rag_name: &str) -> String {
    format!(
        "{}_API_KEY",
        rag_name.to_uppercase().replace(['-', ' '], "_")
    )
}

fn driver_auth_header(driver: &str) -> (&'static str, &'static str) {
    match driver {
        "qdrant" => ("api-key", "%s"),
        _ => ("Authorization", "Bearer %s"),
    }
}

/// Offers each option by its display line and hands back the value of
/// the one chosen.
fn select_option(
    prompter: &dyn Prompter,
    question: &str,
    options: Vec<SelectOption>,
) -> Result<String> {
    let displays = options.iter().map(ToString::to_string).collect();
    let chosen = select_closed(prompter, question, displays)?;
    let value = options
        .into_iter()
        .find(|option| option.display == chosen)
        .map(|option| option.value)
        .expect("select_closed only hands back an offered option");
    Ok(value)
}

/// Asks `label` until the answer parses as a count; a rejected one is
/// asked again with `reason` in front of the label.
fn count_input(
    prompter: &dyn Prompter,
    label: &str,
    default: usize,
    help: Option<&str>,
    reason: &str,
) -> Result<usize> {
    let default = default.to_string();
    let mut question = label.to_string();
    loop {
        let answer = input(prompter, &question, Some(&default), help)?;
        match answer.parse::<usize>() {
            Ok(value) => return Ok(value),
            Err(_) => question = reask(reason, label),
        }
    }
}

/// The Qdrant host, asked until it is non-empty and names a host rather
/// than a bracketed IPv6 literal.
fn ask_qdrant_host(prompter: &dyn Prompter) -> Result<String> {
    let label = "Host (e.g. qdrant.company.com:6333):";
    let mut question = label.to_string();
    loop {
        let answer = required_input(prompter, &question, None, None)?;
        if !answer.contains('[') && !answer.contains(']') {
            return Ok(answer);
        }
        question = reask(
            "Bracketed IPv6 literals are not supported; use a hostname.",
            label,
        );
    }
}

/// The vault secret name for the instance's API key, or `None` when the
/// instance needs no key.
fn ask_api_key_secret_name(prompter: &dyn Prompter) -> Result<Option<String>> {
    let needs_key = confirm(prompter, "Does this instance require an API key?", true)?;
    if !needs_key {
        return Ok(None);
    }
    required_input(
        prompter,
        "Vault secret name for API key:",
        Some("QDRANT_API_KEY"),
        None,
    )
    .map(Some)
}

/// The collection to attach to, asked once the instance has answered.
fn choose_collection(prompter: &dyn Prompter, collections: Vec<String>) -> Result<String> {
    select_closed(prompter, "Select collection:", collections)
}

/// Whether to attach to a collection the scroll found empty; declining is
/// fatal.
///
/// Attaching is not necessarily wrong (another tool may be about to fill
/// it), but accepting silently yields a RAG that answers every query with
/// nothing and never explains why, and none of the later checks can tell
/// that apart from a misconfiguration. Asked defaulting to no, so it
/// cannot happen by accident; `attach` already refuses to run
/// non-interactively, so there is no unattended path through this prompt.
fn confirm_empty_collection(prompter: &dyn Prompter, collection: &str) -> Result<()> {
    let warning = format!(
        "Collection '{collection}' contains no points. Queries will return \
         nothing until something writes to it."
    );
    println!("⚠️  {warning}");
    let attach_anyway = confirm_with_help(
        prompter,
        "Attach to this empty collection anyway?",
        false,
        &warning,
    )?;
    if !attach_anyway {
        bail!("Collection '{collection}' is empty; nothing to attach to.");
    }
    Ok(())
}

fn select_embedding_model(models: &[&Model], prompter: &dyn Prompter) -> Result<String> {
    let max_width = models.iter().map(|v| v.id().len()).max().unwrap_or(0);
    let models: Vec<_> = models
        .iter()
        .map(|v| SelectOption::new(v.id(), v.description(), max_width))
        .collect();
    select_option(prompter, "Select embedding model:", models)
}

pub(crate) fn select_rag_driver(prompter: &dyn Prompter) -> Result<String> {
    #[cfg(target_env = "musl")]
    {
        let _ = prompter;
        println!(
            "Note: the duckdb RAG driver is only available in GNU builds of coyote \
             (musl builds are statically linked and cannot load DuckDB extensions). \
             Using the yaml driver."
        );
        Ok("yaml".to_string())
    }
    #[cfg(not(target_env = "musl"))]
    {
        let options = vec![
            "yaml:   portable, in-memory HNSW; usable from several Coyote processes at once (default)".to_string(),
            "duckdb: persistent on-disk store; vectors and content survive restarts; HNSW approximate search.".to_string(),
        ];
        let sel = select_closed(prompter, "RAG storage driver:", options)?;
        if sel.starts_with("duckdb") {
            println!(
                "Note: several Coyote processes can query a duckdb RAG at the same time, \
                 but while one process is ingesting or rebuilding it the others cannot \
                 read it until that finishes. Changing its driver later means deleting \
                 and recreating the RAG."
            );
            Ok("duckdb".to_string())
        } else {
            Ok("yaml".to_string())
        }
    }
}

const EXTRACTOR_SKIP: &str = "Skip";

fn select_extractor_model(models: &[&Model], prompter: &dyn Prompter) -> Result<Option<String>> {
    if models.is_empty() {
        return Ok(None);
    }
    let pad = models
        .iter()
        .map(|v| v.id().len())
        .max()
        .unwrap_or(0)
        .max(EXTRACTOR_SKIP.len());
    let mut options = vec![SelectOption::new(
        EXTRACTOR_SKIP.to_string(),
        "vector + full text search only (no graph)".to_string(),
        pad,
    )];
    options.extend(
        models
            .iter()
            .map(|v| SelectOption::new(v.id(), v.description(), pad)),
    );
    let chosen = select_option(
        prompter,
        "Extractor model for graph-based RAG (optional):",
        options,
    )?;
    Ok(if chosen == EXTRACTOR_SKIP {
        None
    } else {
        Some(chosen)
    })
}

#[derive(Debug)]
struct SelectOption {
    pub value: String,
    pub display: String,
}

impl SelectOption {
    pub fn new(value: String, description: String, pad: usize) -> Self {
        let display = if description.is_empty() {
            format!("{value:<pad$}")
        } else {
            format!("{value:<pad$} ({description})")
        };
        Self { value, display }
    }
}

impl fmt::Display for SelectOption {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.display)
    }
}

fn set_chunk_size(model: &Model, prompter: &dyn Prompter) -> Result<usize> {
    let help_message = model
        .max_tokens_per_chunk()
        .map(|v| format!("The model's max_tokens is {v}"));
    count_input(
        prompter,
        "Set chunk size:",
        model.default_chunk_size(),
        help_message.as_deref(),
        "Must be an integer.",
    )
}

fn set_graph_hops(default_value: usize, prompter: &dyn Prompter) -> Result<usize> {
    count_input(
        prompter,
        "Set graph expansion hops:",
        default_value,
        Some(
            "Number of hops to expand from matched entities (0 = seed nodes only, 1 = direct neighbors, 2 = neighbors of neighbors)",
        ),
        "Must be a non-negative integer.",
    )
}

fn set_chunk_overlay(default_value: usize, prompter: &dyn Prompter) -> Result<usize> {
    count_input(
        prompter,
        "Set chunk overlay:",
        default_value,
        None,
        "Must be an integer.",
    )
}

fn add_documents(prompter: &dyn Prompter) -> Result<Vec<String>> {
    let text = required_input(
        prompter,
        "Add documents:",
        None,
        Some("e.g. file;dir/;dir/**/*.{md,mdx};loader:resource;url;website/**"),
    )?;
    let paths = text
        .split(';')
        .filter_map(|v| {
            let v = v.trim().to_string();
            if v.is_empty() { None } else { Some(v) }
        })
        .collect();
    Ok(paths)
}

async fn resolve_paths<T: AsRef<str>>(
    loaders: &HashMap<String, String>,
    paths: &[T],
) -> Result<(
    IndexSet<String>,
    IndexSet<String>,
    IndexSet<String>,
    IndexSet<String>,
    IndexSet<String>,
)> {
    let mut document_paths = IndexSet::new();
    let mut recursive_urls = IndexSet::new();
    let mut urls = IndexSet::new();
    let mut protocol_paths = IndexSet::new();
    let mut absolute_paths = vec![];
    for path in paths {
        let path = path.as_ref().trim();
        if is_url(path) {
            if let Some(start_url) = path.strip_suffix("**") {
                recursive_urls.insert(start_url.to_string());
            } else {
                urls.insert(path.to_string());
            }
            document_paths.insert(path.to_string());
        } else if is_loader_protocol(loaders, path) {
            protocol_paths.insert(path.to_string());
            document_paths.insert(path.to_string());
        } else {
            let resolved_path = resolve_home_dir(path);
            let absolute_path = to_absolute_path(&resolved_path)
                .with_context(|| format!("Invalid path '{path}'"))?;
            absolute_paths.push(resolved_path);
            document_paths.insert(absolute_path);
        }
    }
    let local_paths = expand_glob_paths(&absolute_paths, false).await?;
    Ok((
        document_paths,
        recursive_urls,
        urls,
        protocol_paths,
        local_paths,
    ))
}

fn progress(spinner: &Option<Spinner>, message: String) {
    if let Some(spinner) = spinner {
        let _ = spinner.set_message(message);
    }
}

/// Decide whether a just-loaded document may skip re-chunking and re-embedding.
///
/// Returns the position of the matching `FileId` within `to_deleted[hash]`, together with
/// that `FileId`. The caller needs the position to un-mark the file for deletion. `None`
/// means "ingest this document": either a full re-ingest was requested, or no
/// already-indexed file has both this content hash and this path.
fn find_hash_skip(
    force_reingest: bool,
    to_deleted: &IndexMap<String, Vec<FileId>>,
    files: &IndexMap<FileId, RagFile>,
    hash: &str,
    path: &str,
) -> Option<(usize, FileId)> {
    if force_reingest {
        return None;
    }
    let file_ids = to_deleted.get(hash)?;
    file_ids
        .iter()
        .enumerate()
        .find(|(_, v)| files[*v].path == path)
        .map(|(i, v)| (i, *v))
}

/// Global score sort + dedup keeping the best score per document.
///
/// NO overall cap: each `provider.vector_search` call already returns <= top_k,
/// so the pool is bounded by `top_k * query_chunks`, and `reciprocal_rank_fusion`
/// truncates to `top_k` itself. Capping here would let whichever query chunk has
/// the strongest absolute scores crowd out every other chunk's hits.
fn merge_vector_results(mut results: Vec<(DocumentId, f32)>) -> Vec<(DocumentId, f32)> {
    debug_assert!(
        results.iter().all(|(_, score)| score.is_finite()),
        "provider returned a non-finite score; NaN silently degrades sort order"
    );
    results.sort_by(|a, b| b.1.total_cmp(&a.1));
    let mut seen = IndexSet::new();
    results
        .into_iter()
        .filter(|(id, _)| seen.insert(*id))
        .collect()
}

/// The text a search runs on: the typed words without their image positions.
fn search_query(text: &str) -> String {
    strip_image_slots(text)
}

/// Retrieved documents and the template lose any `IMAGE_SLOT`, so only the
/// user's own text can place an image. The template is filled in one pass,
/// so a placeholder inside a retrieved document stays literal text.
fn fill_rag_template(template: &str, context: &str, sources: &str, input: &str) -> String {
    let fills = [
        ("__CONTEXT__", strip_image_slots(context)),
        ("__SOURCES__", strip_image_slots(sources)),
        ("__INPUT__", input.to_string()),
    ];
    let template = strip_image_slots(template);
    let mut filled = String::with_capacity(template.len());
    let mut rest = template.as_str();
    while let Some((at, placeholder, value)) = fills
        .iter()
        .filter_map(|(placeholder, value)| Some((rest.find(placeholder)?, placeholder, value)))
        .min_by_key(|(at, ..)| *at)
    {
        filled.push_str(&rest[..at]);
        filled.push_str(value);
        rest = &rest[at + placeholder.len()..];
    }
    filled.push_str(rest);
    filled
}

fn reciprocal_rank_fusion(
    list_of_document_ids: Vec<Vec<DocumentId>>,
    list_of_weights: Vec<f32>,
    top_k: usize,
) -> Vec<DocumentId> {
    let rrf_k = top_k * 2;
    let mut map: IndexMap<DocumentId, f32> = IndexMap::new();
    for (document_ids, weight) in list_of_document_ids.into_iter().zip(list_of_weights) {
        for (index, &item) in document_ids.iter().enumerate() {
            *map.entry(item).or_default() += (1.0 / ((rrf_k + index + 1) as f32)) * weight;
        }
    }
    let mut sorted_items: Vec<(DocumentId, f32)> = map.into_iter().collect();
    sorted_items.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(Ordering::Equal));

    sorted_items
        .into_iter()
        .take(top_k)
        .map(|(v, _)| v)
        .collect()
}

async fn probe_embedding_dim(app: &AppConfig, model_id: &str) -> Result<usize> {
    let model = Model::retrieve_model(app, model_id, ModelType::Embedding)?;
    let client = init_client(&Arc::new(app.clone()), model)?;
    let probe = EmbeddingsData::new(vec!["dimension probe".into()], false);
    let out = client.embeddings(&probe).await.with_context(|| {
        format!(
            "Failed to probe the embedding dimension of model '{model_id}'. \
                 Creating a duckdb RAG requires one call to the embedding endpoint."
        )
    })?;
    let dim = out.vectors.first().map(|v| v.len()).unwrap_or(0);
    let (usage, estimated) = reported_or_estimated(out.usage, || probe.estimated_usage());
    usage_ledger::record_detached(
        app,
        &UsageTags::default(),
        UsagePurpose::Embeddings,
        client.model(),
        &usage,
        estimated,
    );

    if dim == 0 {
        bail!("Embedding model '{model_id}' returned an empty vector during the dimension probe");
    }

    Ok(dim)
}

/// The provider's reported usage, or a local estimate when it reported none;
/// the flag is true for the estimate.
fn reported_or_estimated(
    reported: Option<TokenUsage>,
    estimate: impl FnOnce() -> TokenUsage,
) -> (TokenUsage, bool) {
    match reported {
        Some(usage) => (usage, false),
        None => (estimate(), true),
    }
}

/// True only for "the vault does not hold this key".
///
/// Everything else — an auth failure, a provider outage, or the vault being
/// disabled because Coyote is running inside a sandbox — must NOT be treated as
/// a missing secret. Offering to create one in those cases would prompt for a
/// value that cannot be stored and bury the real reason.
fn is_missing_secret(err: &anyhow::Error) -> bool {
    matches!(
        err.downcast_ref::<SecretError>(),
        Some(SecretError::NotFound { .. })
    )
}

/// Reads `secret_name` out of the vault, offering to create it in place when the
/// vault simply does not hold it yet.
///
/// Sending the user off to run `coyote --add-secret` mid-wizard discarded every
/// answer they had already given. `Vault::add_secret` does the masked prompt,
/// the provider write and the confirmation line, so this defers to it rather
/// than collecting or storing the value itself.
fn resolve_or_create_api_key_secret(
    vault: &Vault,
    secret_name: &str,
    prompter: &dyn Prompter,
) -> Result<String> {
    let read_err = match vault.get_secret(secret_name, false) {
        Ok(secret) => return Ok(secret),
        Err(err) => err,
    };
    if !is_missing_secret(&read_err) {
        return Err(read_err)
            .with_context(|| format!("Cannot read secret '{secret_name}' from the vault"));
    }

    let create = confirm(
        prompter,
        format!("Secret '{secret_name}' is not in the vault. Create it now?"),
        true,
    )?;
    if !create {
        bail!(
            "This instance needs an API key, so '{secret_name}' has to exist before \
             attaching. Add it with `coyote --add-secret {secret_name}` and re-run, or \
             re-run and answer 'no' when asked whether the instance requires an API key."
        );
    }

    vault
        .add_secret(secret_name, prompter)
        .with_context(|| format!("Failed to store secret '{secret_name}' in the vault"))?;
    vault
        .get_secret(secret_name, false)
        .with_context(|| format!("Secret '{secret_name}' is unreadable after being stored"))
}

/// Resolves `{{SECRET}}` placeholders in every `driver_config` value against the
/// vault, returning a DETACHED copy.
///
/// Three properties this must preserve, each of which has already bitten:
///
///  1. The resolved values never go back into `RagData`. `Rag::save()`
///     serializes `self.data`, and `.set rag_top_k`, `.set rag_reranker_model`
///     and every post-sync save call it — so a resolved credential parked in
///     `data.driver_config` gets written to the RAG's YAML file in plaintext the
///     next time the user changes any setting.
///  2. The literal `{{NAME}}` text survives in `data` and on disk. Sandbox
///     credential provisioning parses that placeholder back out of the file to
///     learn which vault secret to bind into the sandbox; resolve it away and
///     provisioning silently finds nothing to register.
///  3. Only `driver_config` is interpolated, never the whole file. The rest of a
///     RAG file is ingested document text and vectors — where `{{...}}` is
///     ordinary content (Jinja, Mustache, Vue, Go templates) that would be read
///     as a secret reference, blanked to `""`, and persisted on the next save.
///     `driver_config` is small and is the only place credentials live.
fn resolve_driver_config(
    driver_config: &IndexMap<String, String>,
    vault: &Vault,
    rag_name: &str,
) -> Result<IndexMap<String, String>> {
    resolve_driver_config_with(driver_config, rag_name, |value| {
        interpolate_secrets(value, vault)
    })
}

/// Interpolation core, taking the resolver as an argument so it can be exercised
/// without a vault. Mirrors `interpolate_secrets` / `interpolate_secrets_with`.
fn resolve_driver_config_with<F>(
    driver_config: &IndexMap<String, String>,
    rag_name: &str,
    mut interpolate: F,
) -> Result<IndexMap<String, String>>
where
    F: FnMut(&str) -> Result<(String, Vec<String>)>,
{
    let mut resolved = IndexMap::with_capacity(driver_config.len());
    let mut missing: Vec<String> = Vec::new();
    for (key, value) in driver_config {
        let (value, value_missing) = interpolate(value).with_context(|| {
            format!("Failed to resolve '{key}' in driver_config for RAG '{rag_name}'")
        })?;
        missing.extend(value_missing);
        resolved.insert(key.clone(), value);
    }

    // A secret the vault does not hold is NOT an error inside
    // `interpolate_secrets`: it substitutes the empty string and only reports the
    // name. Accepting that ships an empty credential, and the user sees an
    // unexplained 401 from the server instead of the typo they made.
    if !missing.is_empty() {
        missing.sort();
        missing.dedup();
        bail!(
            "RAG '{rag_name}' references secrets that are missing from the vault: {}. \
             Add them with `coyote --add-secret <name>`, then try again.",
            missing.join(", ")
        );
    }

    Ok(resolved)
}

fn rag_progress() -> OutputSink {
    OutputSink::diagnostic()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hooks::{HookDef, HooksMap, test_sink};
    use crate::prompt::{
        HeadlessPrompter, NeedsHuman, PromptAction, PromptAnswer, ScriptedPrompter,
    };
    use crate::sandbox::kit;
    use crate::testing::{CacheDirGuard, TempLocalVault};
    use serial_test::serial;
    use std::path::PathBuf;

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(tag: &str) -> Self {
            let unique = crate::testing::unique_dir_suffix();
            let path = env::temp_dir().join(format!("coyote-rag-{tag}-{unique}"));
            fs::create_dir_all(&path).unwrap();
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn rag_hooks_ctx(marker: &str) -> RequestContext {
        let mut hooks_map = HooksMap::default();
        for event in ["rag.sync.started", "rag.sync.completed", "rag.sync.failed"] {
            hooks_map.insert(
                event.to_string(),
                vec![HookDef {
                    name: format!("{marker}-{event}"),
                    command: "true".to_string(),
                }],
            );
        }
        let mut app = AppState::test_default();
        app.config = Arc::new(AppConfig {
            hooks: hooks_map,
            ..Default::default()
        });
        RequestContext::new(Arc::new(app), WorkingMode::Cmd)
    }

    fn rag_captures(marker: &str) -> Vec<test_sink::Capture> {
        test_sink::snapshot()
            .into_iter()
            .filter(|capture| capture.hook_name.starts_with(marker))
            .collect()
    }

    fn buildable_data() -> RagData {
        RagData {
            driver: "yaml".to_string(),
            // The only embedding model resolvable in tests: the model
            // registry is a process-global OnceLock pre-seeded by
            // `seed_model_registries` in the request_context tests.
            embedding_model: "test-seeded:test-embedder".to_string(),
            chunk_size: 1000,
            chunk_overlap: 100,
            top_k: 5,
            ..Default::default()
        }
    }

    /// An AppConfig whose client list can construct the "test-seeded"
    /// embeddings client: init_with_config instantiates the client even
    /// when a sync has nothing to embed.
    fn seeded_client_app() -> AppConfig {
        let mut client = ClientConfig::default();
        if let ClientConfig::OpenAIConfig(config) = &mut client {
            config.name = Some("test-seeded".to_string());
            let mut embedder = ModelData::new("test-embedder");
            embedder.model_type = "embedding".to_string();
            config.models = vec![embedder];
        }
        AppConfig {
            clients: vec![client],
            ..Default::default()
        }
    }

    fn init_config() -> RagInitConfig {
        RagInitConfig {
            embedding_model: Some("test-seeded:test-embedder".to_string()),
            chunk_size: Some(1000),
            chunk_overlap: Some(100),
            ..Default::default()
        }
    }

    fn yaml_rag(name: &str, path: &Path, data: RagData) -> Rag {
        Rag {
            app_config: Arc::new(AppConfig::default()),
            name: name.to_string(),
            path: path.display().to_string(),
            embedding_model: Model::new("openai", "text-embedding-3-small"),
            bm25: data.build_bm25(),
            provider: Box::new(YamlProvider::from_data(&data)),
            node_to_docs: IndexMap::new(),
            data,
            last_sources: RwLock::new(None),
        }
    }

    #[tokio::test]
    #[serial]
    async fn refresh_document_paths_fires_started_then_completed_with_doc_count() {
        let _sink = test_sink::install();
        let marker = "rag-sync-ok-v5k";
        let dir = TempDir::new("sync-hooks-ok");
        let doc = dir.path.join("doc.txt");
        fs::write(&doc, "hello rag hooks").unwrap();
        let doc_path = doc.display().to_string();

        // The prepopulated file entry must use the exact string
        // sync_documents resolves, so the sync sees an unchanged corpus and
        // never needs an embeddings client.
        let loaders = HashMap::new();
        let (_, _, _, _, local_paths) = resolve_paths(&loaders, std::slice::from_ref(&doc_path))
            .await
            .unwrap();
        let resolved_path = local_paths.iter().next().unwrap().clone();

        let mut data = buildable_data();
        data.next_file_id = 1;
        data.files.insert(
            0,
            RagFile {
                hash: sha256("hello rag hooks"),
                path: resolved_path,
                documents: vec![],
            },
        );
        let rag_path = dir.path.join("kb.yaml");
        let rag_path_display = rag_path.display().to_string();
        let mut rag = yaml_rag("kb", &rag_path, data);
        let sync_hooks = RagSyncHooks::resolve(&rag_hooks_ctx(marker));

        rag.refresh_document_paths(
            &[doc_path],
            false,
            false,
            &AppConfig::default(),
            RagInitRun {
                abort_signal: create_abort_signal(),
                sync_hooks,
                prompter: &ScriptedPrompter::refusing(),
            },
        )
        .await
        .unwrap();

        let captures = rag_captures(marker);
        assert_eq!(captures.len(), 2, "{captures:?}");
        assert_eq!(captures[0].hook_name, format!("{marker}-rag.sync.started"));
        assert_eq!(
            captures[0].envs.get("COYOTE_RAG_NAME").map(String::as_str),
            Some("kb")
        );
        assert_eq!(
            captures[0].envs.get("COYOTE_RAG_PATH").map(String::as_str),
            Some(rag_path_display.as_str())
        );
        assert_eq!(
            captures[1].hook_name,
            format!("{marker}-rag.sync.completed")
        );
        assert_eq!(
            captures[1]
                .envs
                .get("COYOTE_RAG_DOC_COUNT")
                .map(String::as_str),
            Some("1")
        );
    }

    #[tokio::test]
    #[serial]
    async fn refresh_document_paths_fires_started_then_failed_on_sync_error() {
        let _sink = test_sink::install();
        let marker = "rag-sync-fail-b8m";
        let dir = TempDir::new("sync-hooks-fail");
        let missing = dir.path.join("missing.txt").display().to_string();
        let rag_path = dir.path.join("kb.yaml");
        let mut rag = yaml_rag("kb", &rag_path, buildable_data());
        let sync_hooks = RagSyncHooks::resolve(&rag_hooks_ctx(marker));

        let result = rag
            .refresh_document_paths(
                &[missing],
                false,
                false,
                &AppConfig::default(),
                RagInitRun {
                    abort_signal: create_abort_signal(),
                    sync_hooks,
                    prompter: &ScriptedPrompter::refusing(),
                },
            )
            .await;

        assert!(result.is_err(), "syncing a nonexistent document must fail");
        let captures = rag_captures(marker);
        assert_eq!(captures.len(), 2, "{captures:?}");
        assert_eq!(captures[0].hook_name, format!("{marker}-rag.sync.started"));
        assert_eq!(captures[1].hook_name, format!("{marker}-rag.sync.failed"));
        assert_eq!(
            captures[1].envs.get("COYOTE_RAG_NAME").map(String::as_str),
            Some("kb")
        );
        assert!(
            captures[1]
                .envs
                .get("COYOTE_ERROR")
                .is_some_and(|error| !error.is_empty())
        );
    }

    #[tokio::test]
    #[serial]
    async fn init_with_config_fires_started_then_completed_after_save() {
        let _sink = test_sink::install();
        let marker = "rag-init-ok-q7t";
        let dir = TempDir::new("init-hooks-ok");
        // An empty document syncs without embedding anything, so the build
        // needs no live embeddings endpoint.
        let doc = dir.path.join("doc.txt");
        fs::write(&doc, "").unwrap();
        let save_path = dir.path.join("kb.yaml");
        let sync_hooks = RagSyncHooks::resolve(&rag_hooks_ctx(marker));
        let prompter = ScriptedPrompter::refusing();

        let rag = Rag::init_with_config(
            &seeded_client_app(),
            "kb-init",
            &save_path,
            &[doc.display().to_string()],
            &init_config(),
            RagInitRun {
                abort_signal: create_abort_signal(),
                sync_hooks,
                prompter: &prompter,
            },
        )
        .await
        .unwrap();

        assert_eq!(rag.file_count(), 1);
        assert!(
            save_path.exists(),
            "completed must only fire after the knowledge base was saved"
        );
        let captures = rag_captures(marker);
        assert_eq!(captures.len(), 2, "{captures:?}");
        assert_eq!(captures[0].hook_name, format!("{marker}-rag.sync.started"));
        assert_eq!(
            captures[1].hook_name,
            format!("{marker}-rag.sync.completed")
        );
        assert_eq!(
            captures[1]
                .envs
                .get("COYOTE_RAG_DOC_COUNT")
                .map(String::as_str),
            Some("1")
        );
    }

    #[tokio::test]
    #[serial]
    async fn init_with_config_fires_failed_when_save_fails() {
        let _sink = test_sink::install();
        let marker = "rag-init-save-fail-w2j";
        let dir = TempDir::new("init-hooks-save-fail");
        let doc = dir.path.join("doc.txt");
        fs::write(&doc, "").unwrap();
        // A regular file where save() expects a parent directory makes the
        // save fail after a successful sync.
        let blocker = dir.path.join("blocker");
        fs::write(&blocker, "not a directory").unwrap();
        let save_path = blocker.join("kb.yaml");
        let sync_hooks = RagSyncHooks::resolve(&rag_hooks_ctx(marker));
        let prompter = ScriptedPrompter::refusing();

        let result = Rag::init_with_config(
            &seeded_client_app(),
            "kb-init",
            &save_path,
            &[doc.display().to_string()],
            &init_config(),
            RagInitRun {
                abort_signal: create_abort_signal(),
                sync_hooks,
                prompter: &prompter,
            },
        )
        .await;

        assert!(
            result.is_err(),
            "an unwritable save path must fail the init"
        );
        let captures = rag_captures(marker);
        assert_eq!(captures.len(), 2, "{captures:?}");
        assert_eq!(captures[0].hook_name, format!("{marker}-rag.sync.started"));
        assert_eq!(captures[1].hook_name, format!("{marker}-rag.sync.failed"));
        assert!(
            captures[1]
                .envs
                .get("COYOTE_ERROR")
                .is_some_and(|error| !error.is_empty())
        );
    }

    // The user-abort arm in abortable_run_with_spinner_rx only exists when
    // stdout is a terminal, so a unit test cannot reach it; its
    // "Aborted." error surfaces through the same `synced` Err arm this
    // sync error drives.
    #[tokio::test]
    #[serial]
    async fn init_with_config_fires_failed_on_sync_error() {
        let _sink = test_sink::install();
        let marker = "rag-init-fail-d4n";
        let dir = TempDir::new("init-hooks-fail");
        let missing = dir.path.join("missing.txt").display().to_string();
        let save_path = dir.path.join("kb.yaml");
        let sync_hooks = RagSyncHooks::resolve(&rag_hooks_ctx(marker));
        let prompter = ScriptedPrompter::refusing();

        let result = Rag::init_with_config(
            &seeded_client_app(),
            "kb-init",
            &save_path,
            &[missing],
            &init_config(),
            RagInitRun {
                abort_signal: create_abort_signal(),
                sync_hooks,
                prompter: &prompter,
            },
        )
        .await;

        assert!(result.is_err(), "syncing a nonexistent document must fail");
        assert!(!save_path.exists());
        let captures = rag_captures(marker);
        assert_eq!(captures.len(), 2, "{captures:?}");
        assert_eq!(captures[0].hook_name, format!("{marker}-rag.sync.started"));
        assert_eq!(captures[1].hook_name, format!("{marker}-rag.sync.failed"));
        assert!(
            captures[1]
                .envs
                .get("COYOTE_ERROR")
                .is_some_and(|error| !error.is_empty())
        );
    }

    #[tokio::test]
    #[serial]
    async fn pure_load_fires_no_rag_sync_events() {
        let _sink = test_sink::install();
        test_sink::drain();
        let dir = TempDir::new("sync-hooks-load");
        let path = dir.path.join("kb.yaml");
        fs::write(&path, serde_yaml::to_string(&buildable_data()).unwrap()).unwrap();

        let rag = Rag::load(&AppConfig::default(), "kb", &path).await.unwrap();

        assert_eq!(rag.file_count(), 0);
        let captures = test_sink::drain();
        assert!(
            captures.is_empty(),
            "a pure load must dispatch no hooks: {captures:?}"
        );
    }

    fn content_length(head: &[u8]) -> usize {
        String::from_utf8_lossy(head)
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length").then(|| {
                    value
                        .trim()
                        .parse()
                        .unwrap_or_else(|e| panic!("unparseable Content-Length {value:?}: {e}"))
                })
            })
            .unwrap_or(0)
    }

    /// A graph `rag` node in a spawned child searches under `NotOwned`; the
    /// search still runs to the task's own result. Under `cargo test` stdout
    /// is not a terminal, so this pins the public signature and the result
    /// plumbing; the `NotOwned` select body is pinned in spinner.rs. The
    /// embeddings request is answered by a one-shot local server so nothing
    /// leaves the host.
    #[tokio::test]
    async fn search_under_not_owned_returns_the_task_result() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            // Read the whole POST (headers, then Content-Length bytes of
            // body) before answering, so a request sent in two segments
            // cannot race the response.
            let mut request = Vec::new();
            let mut chunk = [0u8; 4096];
            let header_end = loop {
                let n = sock.read(&mut chunk).await.unwrap();
                assert!(n > 0, "client closed before the headers ended");
                request.extend_from_slice(&chunk[..n]);
                if let Some(pos) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos + 4;
                }
            };
            let content_length = content_length(&request[..header_end]);
            while request.len() < header_end + content_length {
                let n = sock.read(&mut chunk).await.unwrap();
                assert!(n > 0, "client closed before the body ended");
                request.extend_from_slice(&chunk[..n]);
            }
            let body = r#"{"data":[{"embedding":[1.0,0.0,0.0]}]}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            sock.write_all(response.as_bytes()).await.unwrap();
        });

        let mut client = ClientConfig::default();
        if let ClientConfig::OpenAIConfig(config) = &mut client {
            config.name = Some("local-embedder".to_string());
            config.api_key = Some("test-key".to_string());
            config.api_base = Some(format!("http://{addr}"));
            config.extra = Some(ExtraConfig {
                proxy: Some("-".to_string()),
                ..Default::default()
            });
            let mut embedder = ModelData::new("embed");
            embedder.model_type = "embedding".to_string();
            config.models = vec![embedder];
        }
        let mut data = RagData::new(
            "local-embedder:embed".into(),
            100,
            10,
            None,
            5,
            None,
            GraphRagConfig::default(),
        );
        data.files.insert(
            0,
            RagFile {
                hash: "abc".into(),
                path: "notes.txt".into(),
                documents: vec![RagDocument::new("the only chunk")],
            },
        );
        data.vectors
            .insert(DocumentId::new(0, 0), vec![1.0, 0.0, 0.0]);
        let dir = TempDir::new("search-not-owned");
        let mut rag = yaml_rag("kb", &dir.path.join("kb.yaml"), data);
        rag.app_config = Arc::new(AppConfig {
            clients: vec![client],
            ..Default::default()
        });
        rag.embedding_model = Model::new("local-embedder", "embed");

        let (embeddings, sources, ids) = rag
            .search(
                "chunk",
                5,
                None,
                create_abort_signal(),
                UserInterrupt::NotOwned,
            )
            .await
            .unwrap();
        server.await.unwrap();

        assert_eq!(ids, vec![DocumentId::new(0, 0)]);
        assert_eq!(embeddings, "[Source: notes.txt]\nthe only chunk");
        assert_eq!(sources, "- notes.txt");
    }

    /// Answers one scripted JSON body per connection, in order, on a
    /// loopback port, so embeddings and rerank calls never leave the host.
    fn serve_json(bodies: Vec<&'static str>) -> std::net::SocketAddr {
        use std::io::{Read, Write};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for body in bodies {
                let (mut sock, _) = listener.accept().unwrap();
                let mut request = Vec::new();
                let mut chunk = [0u8; 4096];
                let header_end = loop {
                    let n = sock.read(&mut chunk).unwrap();
                    assert!(n > 0, "client closed before the headers ended");
                    request.extend_from_slice(&chunk[..n]);
                    if let Some(pos) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                        break pos + 4;
                    }
                };
                let content_length = content_length(&request[..header_end]);
                while request.len() < header_end + content_length {
                    let n = sock.read(&mut chunk).unwrap();
                    assert!(n > 0, "client closed before the body ended");
                    request.extend_from_slice(&chunk[..n]);
                }
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                sock.write_all(response.as_bytes()).unwrap();
            }
        });
        addr
    }

    /// A ledger-enabled config whose `test-seeded` client, the one the model
    /// registry knows, is an openai-compatible endpoint at `addr`.
    fn loopback_ledger_app(addr: std::net::SocketAddr) -> AppConfig {
        let client: ClientConfig = serde_yaml::from_str(&format!(
            "type: openai-compatible\nname: test-seeded\nauth: none\napi_key: unused\n\
             api_base: http://{addr}/v1\nextra:\n  proxy: '-'\n"
        ))
        .unwrap();
        AppConfig {
            clients: vec![client],
            usage_ledger: true,
            ..Default::default()
        }
    }

    fn ledger_lines(guard: &CacheDirGuard) -> Vec<serde_json::Value> {
        let files: Vec<PathBuf> = fs::read_dir(guard.root.join("usage"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(files.len(), 1, "{files:?}");
        fs::read_to_string(&files[0])
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    #[tokio::test]
    #[serial]
    async fn each_embeddings_batch_writes_a_billed_ledger_line() {
        let guard = CacheDirGuard::new("rag-embeddings-ledger");
        let addr = serve_json(vec![
            r#"{"data":[{"embedding":[1.0]}],"usage":{"prompt_tokens":1000000}}"#,
            r#"{"data":[{"embedding":[0.5]}]}"#,
        ]);
        let dir = TempDir::new("embeddings-ledger");
        let mut data = buildable_data();
        data.batch_size = Some(1);
        let mut rag = yaml_rag("kb", &dir.path.join("kb.yaml"), data);
        rag.app_config = Arc::new(loopback_ledger_app(addr));
        let mut embedder = ModelData::new("priced-embedder");
        embedder.model_type = "embedding".to_string();
        embedder.input_price = Some(0.02);
        rag.embedding_model = Model::from_config("test-seeded", &[embedder]).remove(0);

        let vectors = rag
            .create_embeddings(
                EmbeddingsData::new(vec!["abcd".into(), "abcdefgh".into()], false),
                None,
            )
            .await
            .unwrap();

        assert_eq!(vectors, vec![vec![1.0], vec![0.5]]);
        let lines = ledger_lines(&guard);
        assert_eq!(lines.len(), 2, "{lines:?}");
        for line in &lines {
            assert_eq!(line["label"], "embeddings");
            assert_eq!(line["model"], "test-seeded:priced-embedder");
        }
        assert_eq!(lines[0]["input"], 1_000_000);
        assert_eq!(lines[0]["estimated"], false);
        let billed = lines[0]["billed_usd"].as_f64().unwrap();
        assert!((billed - 0.02).abs() < 1e-12, "{billed}");
        // The second batch reported no usage: "abcdefgh" is estimated at 2.
        assert_eq!(lines[1]["input"], 2);
        assert_eq!(lines[1]["estimated"], true);
        let billed = lines[1]["billed_usd"].as_f64().unwrap();
        assert!((billed - 2.0 * 0.02 / 1e6).abs() < 1e-18, "{billed}");
    }

    #[tokio::test]
    #[serial]
    async fn a_reranked_search_writes_an_embeddings_and_a_rerank_ledger_line() {
        let guard = CacheDirGuard::new("rag-rerank-ledger");
        let addr = serve_json(vec![
            r#"{"data":[{"embedding":[1.0,0.0,0.0]}],"usage":{"prompt_tokens":3}}"#,
            r#"{"results":[{"index":0,"relevance_score":0.9}],"usage":{"total_tokens":7}}"#,
        ]);
        let dir = TempDir::new("rerank-ledger");
        let mut data = buildable_data();
        data.files.insert(
            0,
            RagFile {
                hash: "abc".into(),
                path: "notes.txt".into(),
                documents: vec![RagDocument::new("the only chunk")],
            },
        );
        data.vectors
            .insert(DocumentId::new(0, 0), vec![1.0, 0.0, 0.0]);
        let mut rag = yaml_rag("kb", &dir.path.join("kb.yaml"), data);
        rag.app_config = Arc::new(loopback_ledger_app(addr));
        rag.embedding_model = Model::new("test-seeded", "embed");

        let hits = rag
            .hybrid_search("chunk", 5, Some("test-seeded:stub-reranker"))
            .await
            .unwrap();

        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].0, DocumentId::new(0, 0));
        let lines = ledger_lines(&guard);
        let labels: Vec<&str> = lines
            .iter()
            .map(|line| line["label"].as_str().unwrap())
            .collect();
        assert_eq!(labels, ["embeddings", "rerank"]);
        assert_eq!(lines[1]["model"], "test-seeded:stub-reranker");
        assert_eq!(lines[1]["input"], 7);
        assert_eq!(lines[1]["estimated"], false);
        assert_eq!(lines[1]["billed_usd"], serde_json::Value::Null);
    }

    #[tokio::test]
    #[serial]
    async fn the_dimension_probe_writes_an_estimated_unpriced_ledger_line() {
        let guard = CacheDirGuard::new("rag-probe-ledger");
        let addr = serve_json(vec![r#"{"data":[{"embedding":[1.0,0.0,0.0]}]}"#]);
        let app = loopback_ledger_app(addr);

        let dim = probe_embedding_dim(&app, "test-seeded:test-embedder")
            .await
            .unwrap();

        assert_eq!(dim, 3);
        let lines = ledger_lines(&guard);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert_eq!(lines[0]["label"], "embeddings");
        assert_eq!(lines[0]["model"], "test-seeded:test-embedder");
        assert_eq!(lines[0]["estimated"], true);
        assert_eq!(lines[0]["billed_usd"], serde_json::Value::Null);
        assert_eq!(lines[0]["cost_usd"], serde_json::Value::Null);
    }

    /// A knowledge base whose only document is routed through a loader
    /// that always fails, so every sync of it has a failed document.
    fn rag_with_a_failing_document(
        tag: &str,
    ) -> (TempDir, Rag, Vec<String>, HashMap<String, String>) {
        let dir = TempDir::new(tag);
        let doc = dir.path.join("doc.broken");
        std::fs::write(&doc, "body").unwrap();
        let rag = yaml_rag("kb", &dir.path.join("kb.yaml"), buildable_data());
        let loaders = HashMap::from([("broken".to_string(), "false $1".to_string())]);
        (dir, rag, vec![doc.display().to_string()], loaders)
    }

    /// A sync with a document that fails to load asks whether to go on
    /// without it through the prompter, so the full-screen UI shows the
    /// question in its modal; declining aborts the sync.
    #[tokio::test]
    #[serial]
    async fn a_failed_document_under_the_tui_asks_whether_to_continue_through_the_prompter() {
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        let (_dir, mut rag, paths, loaders) = rag_with_a_failing_document("sync-tui-failed-doc");
        let declined = ScriptedPrompter::new(vec![PromptAnswer::Confirmed(false)]);

        let err = rag
            .sync_documents(&paths, true, false, loaders, None, &declined)
            .await
            .unwrap_err();

        let text = err.to_string();
        assert!(
            text.starts_with("Aborted: some documents failed to load"),
            "{text}"
        );
        assert!(!text.contains("Re-run"), "{text}");
        let [req] = declined.requests().try_into().unwrap();
        assert_eq!(req.action, PromptAction::Confirm);
        assert_eq!(req.question, "Some documents failed to load. Continue?");
        assert_eq!(req.default, Some(json!(false)));
    }

    /// Agreeing to go on without the failed document carries the sync past
    /// the question; with nothing left to index it fails on the empty
    /// corpus rather than on the failed document.
    #[tokio::test]
    #[serial]
    async fn continuing_past_a_failed_document_under_the_tui_goes_on_with_the_rest() {
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        let (_dir, mut rag, paths, loaders) =
            rag_with_a_failing_document("sync-tui-failed-doc-continue");
        let accepted = ScriptedPrompter::new(vec![PromptAnswer::Confirmed(true)]);

        let err = rag
            .sync_documents(&paths, true, false, loaders, None, &accepted)
            .await
            .unwrap_err();

        assert_eq!(err.to_string(), "No RAG files");
        assert_eq!(accepted.requests().len(), 1);
    }

    /// With no human attached the question cannot be answered, and the
    /// sync fails with the typed refusal rather than a silent abort.
    #[tokio::test]
    #[serial]
    async fn a_failed_document_under_the_tui_without_a_human_is_a_needs_human_refusal() {
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        let (_dir, mut rag, paths, loaders) =
            rag_with_a_failing_document("sync-tui-failed-doc-headless");

        let err = rag
            .sync_documents(&paths, true, false, loaders, None, &HeadlessPrompter)
            .await
            .unwrap_err();

        assert!(NeedsHuman::caused(&err), "{err}");
    }

    /// Without a terminal or the full-screen UI there is nowhere to show
    /// the question, so the sync aborts without asking.
    #[tokio::test]
    #[serial]
    async fn a_failed_document_without_a_tty_aborts_the_sync_without_asking() {
        let _tui_off = crate::tui::OwnerGuard::shell_for_test();
        let _script = crate::config::conflict::prompt_script::install_non_interactive();
        let (_dir, mut rag, paths, loaders) = rag_with_a_failing_document("sync-no-tty-failed-doc");
        let prompter = ScriptedPrompter::refusing();

        let err = rag
            .sync_documents(&paths, true, false, loaders, None, &prompter)
            .await
            .unwrap_err();

        assert_eq!(err.to_string(), "Aborted: some documents failed to load");
        assert!(prompter.requests().is_empty());
    }

    fn text(value: &str) -> PromptAnswer {
        PromptAnswer::Text(value.to_string())
    }

    fn embedding_model(name: &str, max_tokens_per_chunk: Option<usize>) -> Model {
        let mut data = ModelData::new(name);
        data.model_type = "embedding".to_string();
        data.max_tokens_per_chunk = max_tokens_per_chunk;
        Model::from_config("openai", &[data]).remove(0)
    }

    /// The RAG wizard asks through the prompter, so under the full-screen
    /// UI each question is a closed select or an input carrying the
    /// default and help the inquire widgets showed.
    #[test]
    #[serial]
    fn wizard_prompts_under_the_tui_ask_through_the_prompter() {
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();

        // Under musl the driver question is not asked at all.
        #[cfg(not(target_env = "musl"))]
        {
            let yaml_row = "yaml:   portable, in-memory HNSW; usable from several Coyote processes at once (default)";
            let duckdb_row = "duckdb: persistent on-disk store; vectors and content survive restarts; HNSW approximate search.";
            let driver =
                ScriptedPrompter::new(vec![PromptAnswer::Selected(duckdb_row.to_string())]);
            assert_eq!(select_rag_driver(&driver).unwrap(), "duckdb");
            let [req] = driver.requests().try_into().unwrap();
            assert_eq!(req.action, PromptAction::Select);
            assert_eq!(req.question, "RAG storage driver:");
            assert!(req.closed);
            assert_eq!(
                req.options,
                vec![yaml_row.to_string(), duckdb_row.to_string()]
            );
        }

        let documents = ScriptedPrompter::new(vec![text("a.md; docs/ ;")]);
        assert_eq!(
            add_documents(&documents).unwrap(),
            vec!["a.md".to_string(), "docs/".to_string()]
        );
        let [req] = documents.requests().try_into().unwrap();
        assert_eq!(req.action, PromptAction::Input);
        assert_eq!(req.question, "Add documents:");
        assert_eq!(req.default, None);
        assert_eq!(
            req.help.as_deref(),
            Some("e.g. file;dir/;dir/**/*.{md,mdx};loader:resource;url;website/**")
        );

        let hops = ScriptedPrompter::new(vec![text("2")]);
        assert_eq!(set_graph_hops(1, &hops).unwrap(), 2);
        let [req] = hops.requests().try_into().unwrap();
        assert_eq!(req.action, PromptAction::Input);
        assert_eq!(req.question, "Set graph expansion hops:");
        assert_eq!(req.default, Some(json!("1")));
        assert_eq!(
            req.help.as_deref(),
            Some(
                "Number of hops to expand from matched entities (0 = seed nodes only, 1 = direct neighbors, 2 = neighbors of neighbors)"
            )
        );

        let overlay = ScriptedPrompter::new(vec![text("25")]);
        assert_eq!(set_chunk_overlay(50, &overlay).unwrap(), 25);
        let [req] = overlay.requests().try_into().unwrap();
        assert_eq!(req.action, PromptAction::Input);
        assert_eq!(req.question, "Set chunk overlay:");
        assert_eq!(req.default, Some(json!("50")));
        assert_eq!(req.help, None);

        let sized = ScriptedPrompter::new(vec![text("512")]);
        assert_eq!(
            set_chunk_size(&embedding_model("small", Some(8191)), &sized).unwrap(),
            512
        );
        let [req] = sized.requests().try_into().unwrap();
        assert_eq!(req.action, PromptAction::Input);
        assert_eq!(req.question, "Set chunk size:");
        assert_eq!(req.default, Some(json!("1000")));
        assert_eq!(req.help.as_deref(), Some("The model's max_tokens is 8191"));

        let capless = ScriptedPrompter::new(vec![text("512")]);
        set_chunk_size(&embedding_model("small", None), &capless).unwrap();
        let [req] = capless.requests().try_into().unwrap();
        assert_eq!(req.help, None);

        let small = embedding_model("small", Some(8191));
        let large = embedding_model("text-embedding-3-large", None);
        let pad = large.id().len();
        let displays: Vec<String> = [&small, &large]
            .iter()
            .map(|model| SelectOption::new(model.id(), model.description(), pad).to_string())
            .collect();
        let embedding = ScriptedPrompter::new(vec![PromptAnswer::Selected(displays[0].clone())]);
        assert_eq!(
            select_embedding_model(&[&small, &large], &embedding).unwrap(),
            "openai:small"
        );
        let [req] = embedding.requests().try_into().unwrap();
        assert_eq!(req.action, PromptAction::Select);
        assert_eq!(req.question, "Select embedding model:");
        assert!(req.closed);
        assert_eq!(req.options, displays);
    }

    fn chat_model(name: &str) -> Model {
        let mut data = ModelData::new(name);
        data.model_type = "chat".to_string();
        Model::from_config("openai", &[data]).remove(0)
    }

    /// The extractor question is a closed select with the skip row first;
    /// skipping yields no extractor and the model row yields its id.
    #[test]
    #[serial]
    fn select_extractor_model_under_the_tui_asks_through_the_prompter() {
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        let model = chat_model("test-chat");
        let pad = model.id().len().max(EXTRACTOR_SKIP.len());
        let skip_row = SelectOption::new(
            EXTRACTOR_SKIP.to_string(),
            "vector + full text search only (no graph)".to_string(),
            pad,
        )
        .to_string();
        let model_row = SelectOption::new(model.id(), model.description(), pad).to_string();

        let skipped = ScriptedPrompter::new(vec![PromptAnswer::Selected(skip_row.clone())]);
        assert_eq!(select_extractor_model(&[&model], &skipped).unwrap(), None);
        let [req] = skipped.requests().try_into().unwrap();
        assert_eq!(req.action, PromptAction::Select);
        assert_eq!(
            req.question,
            "Extractor model for graph-based RAG (optional):"
        );
        assert!(req.closed);
        assert_eq!(req.options, vec![skip_row, model_row.clone()]);

        let chosen = ScriptedPrompter::new(vec![PromptAnswer::Selected(model_row)]);
        assert_eq!(
            select_extractor_model(&[&model], &chosen).unwrap(),
            Some(model.id())
        );

        let none = ScriptedPrompter::refusing();
        assert_eq!(select_extractor_model(&[], &none).unwrap(), None);
        assert!(none.requests().is_empty());
    }

    /// A missing API key secret is offered for creation through the
    /// prompter; declining names the secret in the refusal.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn a_missing_api_key_secret_under_the_tui_is_offered_through_the_prompter() {
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        let store = TempLocalVault::new("attach-secret");

        let prompter = ScriptedPrompter::new(vec![PromptAnswer::Confirmed(false)]);
        let err = resolve_or_create_api_key_secret(&store.vault, "QDRANT_API_KEY", &prompter)
            .unwrap_err();

        assert!(
            err.to_string()
                .starts_with("This instance needs an API key, so 'QDRANT_API_KEY' has to exist"),
            "{err}"
        );
        let [req] = prompter.requests().try_into().unwrap();
        assert_eq!(req.action, PromptAction::Confirm);
        assert_eq!(
            req.question,
            "Secret 'QDRANT_API_KEY' is not in the vault. Create it now?"
        );
        assert_eq!(req.default, Some(json!(true)));
    }

    #[test]
    #[serial]
    fn ask_qdrant_host_under_the_tui_asks_through_the_prompter() {
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        let prompter = ScriptedPrompter::new(vec![text("qdrant.example:6333")]);
        assert_eq!(ask_qdrant_host(&prompter).unwrap(), "qdrant.example:6333");
        let [req] = prompter.requests().try_into().unwrap();
        assert_eq!(req.action, PromptAction::Input);
        assert_eq!(req.question, "Host (e.g. qdrant.company.com:6333):");
        assert_eq!(req.default, None);
        assert_eq!(req.help, None);
    }

    /// A run with no human refuses the host question with the typed
    /// input refusal and draws nothing on the terminal.
    #[cfg(unix)]
    #[test]
    #[serial]
    fn headless_ask_qdrant_host_is_a_typed_input_refusal_with_nothing_on_stdout() {
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        let (saved, mut reader) = crate::testing::capture_stdout();

        let err = ask_qdrant_host(&HeadlessPrompter).unwrap_err();

        drop(saved);
        let out = crate::testing::read_all(&mut reader);
        assert!(out.is_empty(), "{out:?}");
        assert!(
            matches!(
                err.root_cause().downcast_ref::<NeedsHuman>(),
                Some(NeedsHuman::Prompt(PromptAction::Input))
            ),
            "{err:#}"
        );
    }

    /// The API key question is a confirm defaulting to yes; `yes` is
    /// followed by the secret name input defaulting to `QDRANT_API_KEY`,
    /// `no` ends the question with no secret name.
    #[test]
    #[serial]
    fn ask_api_key_secret_name_under_the_tui_asks_through_the_prompter() {
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        let keyed = ScriptedPrompter::new(vec![PromptAnswer::Confirmed(true), text("MY_KEY")]);
        assert_eq!(
            ask_api_key_secret_name(&keyed).unwrap(),
            Some("MY_KEY".to_string())
        );
        let [needs_key, secret_name] = keyed.requests().try_into().unwrap();
        assert_eq!(needs_key.action, PromptAction::Confirm);
        assert_eq!(needs_key.question, "Does this instance require an API key?");
        assert_eq!(needs_key.default, Some(json!(true)));
        assert_eq!(secret_name.action, PromptAction::Input);
        assert_eq!(secret_name.question, "Vault secret name for API key:");
        assert_eq!(secret_name.default, Some(json!("QDRANT_API_KEY")));
        assert_eq!(secret_name.help, None);

        let keyless = ScriptedPrompter::new(vec![PromptAnswer::Confirmed(false)]);
        assert_eq!(ask_api_key_secret_name(&keyless).unwrap(), None);
        let [req] = keyless.requests().try_into().unwrap();
        assert_eq!(req.action, PromptAction::Confirm);
        assert_eq!(req.question, "Does this instance require an API key?");
    }

    /// The collection question is a closed select over the fetched
    /// collections and hands back the chosen one.
    #[test]
    #[serial]
    fn choose_collection_under_the_tui_asks_through_the_prompter() {
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        let collections = vec!["docs".to_string(), "notes".to_string()];
        let prompter = ScriptedPrompter::new(vec![PromptAnswer::Selected("notes".to_string())]);
        assert_eq!(
            choose_collection(&prompter, collections.clone()).unwrap(),
            "notes"
        );
        let [req] = prompter.requests().try_into().unwrap();
        assert_eq!(req.action, PromptAction::Select);
        assert_eq!(req.question, "Select collection:");
        assert!(req.closed);
        assert_eq!(req.options, collections);
    }

    /// The empty-collection question is a confirm defaulting to no; `yes`
    /// lets the attach go on and `no` ends it naming the collection.
    #[test]
    #[serial]
    fn confirm_empty_collection_under_the_tui_asks_through_the_prompter() {
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        let accepted = ScriptedPrompter::new(vec![PromptAnswer::Confirmed(true)]);
        confirm_empty_collection(&accepted, "docs").unwrap();
        let [req] = accepted.requests().try_into().unwrap();
        assert_eq!(req.action, PromptAction::Confirm);
        assert_eq!(req.question, "Attach to this empty collection anyway?");
        assert_eq!(req.default, Some(json!(false)));
        assert!(
            req.help
                .as_deref()
                .is_some_and(|help| help.contains("Collection 'docs' contains no points")),
            "{:?}",
            req.help
        );

        let declined = ScriptedPrompter::new(vec![PromptAnswer::Confirmed(false)]);
        let err = confirm_empty_collection(&declined, "docs").unwrap_err();
        assert_eq!(
            err.to_string(),
            "Collection 'docs' is empty; nothing to attach to."
        );
        let [req] = declined.requests().try_into().unwrap();
        assert_eq!(req.action, PromptAction::Confirm);
        assert_eq!(req.question, "Attach to this empty collection anyway?");
    }

    /// The attach wizard's opening questions go through the prompter in
    /// order: driver, host, then the API key confirm. Without a key the
    /// next step is the connection, which fails against a closed port.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn attach_under_the_tui_asks_driver_host_and_api_key_through_the_prompter() {
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        let store = TempLocalVault::new("attach-wizard");
        let dir = TempDir::new("attach-wizard-rag");
        let prompter = ScriptedPrompter::new(vec![
            PromptAnswer::Selected("qdrant".to_string()),
            text("127.0.0.1:9"),
            PromptAnswer::Confirmed(false),
        ]);

        let err = Rag::attach(
            &AppConfig::default(),
            &store.vault,
            "kb",
            &dir.path.join("kb.yaml"),
            &prompter,
        )
        .await
        .map(|_| ())
        .unwrap_err();

        assert!(
            err.to_string()
                .contains("Failed to connect to 127.0.0.1:9. Check host and API key."),
            "{err:#}"
        );
        let requests = prompter.requests();
        assert_eq!(requests.len(), 3, "{requests:?}");
        assert_eq!(requests[0].action, PromptAction::Select);
        assert_eq!(requests[0].question, "Select driver:");
        assert!(requests[0].closed);
        assert_eq!(requests[0].options, vec!["qdrant".to_string()]);
        assert_eq!(requests[1].action, PromptAction::Input);
        assert_eq!(requests[1].question, "Host (e.g. qdrant.company.com:6333):");
        assert_eq!(requests[2].action, PromptAction::Confirm);
        assert_eq!(
            requests[2].question,
            "Does this instance require an API key?"
        );
        assert_eq!(requests[2].default, Some(json!(true)));
    }

    /// With no human to answer, every question of the wizard is refused.
    #[test]
    #[serial]
    fn wizard_prompts_without_a_human_are_refused() {
        let model = embedding_model("small", None);
        let errors = [
            add_documents(&HeadlessPrompter).map(|_| ()).unwrap_err(),
            set_graph_hops(1, &HeadlessPrompter)
                .map(|_| ())
                .unwrap_err(),
            set_chunk_overlay(0, &HeadlessPrompter)
                .map(|_| ())
                .unwrap_err(),
            set_chunk_size(&model, &HeadlessPrompter)
                .map(|_| ())
                .unwrap_err(),
            select_embedding_model(&[&model], &HeadlessPrompter)
                .map(|_| ())
                .unwrap_err(),
            ask_qdrant_host(&HeadlessPrompter).map(|_| ()).unwrap_err(),
        ];
        for err in errors {
            assert!(NeedsHuman::caused(&err), "{err:#}");
        }
        #[cfg(not(target_env = "musl"))]
        {
            let err = select_rag_driver(&HeadlessPrompter).unwrap_err();
            assert!(NeedsHuman::caused(&err), "{err:#}");
        }
    }

    /// Without a terminal the init wizard is refused up front, in the
    /// shared refusal shape, before any question is asked.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn init_without_a_terminal_is_refused_before_any_prompt() {
        let _tui_off = crate::tui::OwnerGuard::shell_for_test();
        let _script = crate::config::conflict::prompt_script::install_non_interactive();
        let dir = TempDir::new("init-no-tty");
        let prompter = ScriptedPrompter::refusing();

        let err = Rag::init(
            &AppConfig::default(),
            "kb",
            &dir.path.join("kb.yaml"),
            &[],
            true,
            RagInitRun {
                abort_signal: create_abort_signal(),
                sync_hooks: RagSyncHooks::resolve(&rag_hooks_ctx("init-no-tty")),
                prompter: &prompter,
            },
        )
        .await
        .map(|_| ())
        .unwrap_err();

        assert_eq!(
            err.to_string(),
            "Refusing to initialize RAG knowledge base 'kb' non-interactively. Re-run in a terminal."
        );
        assert!(prompter.requests().is_empty());
    }

    /// The attach wizard is refused the same way: up front, before the
    /// driver question or any secret handling.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn attach_without_a_terminal_is_refused_before_any_prompt() {
        let _tui_off = crate::tui::OwnerGuard::shell_for_test();
        let _script = crate::config::conflict::prompt_script::install_non_interactive();
        let store = TempLocalVault::new("attach-no-tty");
        let dir = TempDir::new("attach-no-tty-rag");
        let prompter = ScriptedPrompter::refusing();

        let err = Rag::attach(
            &AppConfig::default(),
            &store.vault,
            "kb",
            &dir.path.join("kb.yaml"),
            &prompter,
        )
        .await
        .map(|_| ())
        .unwrap_err();

        assert_eq!(
            err.to_string(),
            "Refusing to run the attach wizard for RAG 'kb' non-interactively. Re-run in a terminal."
        );
        assert!(prompter.requests().is_empty());
    }

    /// A configured build with no embedding model anywhere would have to
    /// ask for one; without a terminal it is refused with the remedy that
    /// names the field, before the model list is consulted.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn init_with_config_without_a_terminal_and_no_embedding_model_is_refused_before_any_prompt()
     {
        let _tui_off = crate::tui::OwnerGuard::shell_for_test();
        let _script = crate::config::conflict::prompt_script::install_non_interactive();
        let dir = TempDir::new("init-config-no-tty");
        let doc = dir.path.join("doc.txt");
        fs::write(&doc, "").unwrap();
        let prompter = ScriptedPrompter::refusing();
        let config = RagInitConfig {
            embedding_model: None,
            ..init_config()
        };

        let err = Rag::init_with_config(
            &seeded_client_app(),
            "kb",
            &dir.path.join("kb.yaml"),
            &[doc.display().to_string()],
            &config,
            RagInitRun {
                abort_signal: create_abort_signal(),
                sync_hooks: RagSyncHooks::resolve(&rag_hooks_ctx("init-config-no-tty")),
                prompter: &prompter,
            },
        )
        .await
        .map(|_| ())
        .unwrap_err();

        assert_eq!(
            err.to_string(),
            "Refusing to choose an embedding model for RAG knowledge base 'kb' non-interactively. \
             Re-run in a terminal. Set `embedding_model` on the rag node, or run the agent interactively once."
        );
        assert!(prompter.requests().is_empty());
    }

    /// A rejected answer is asked again with the reason in front of the
    /// label, so the field keeps its name in the modal.
    #[test]
    #[serial]
    fn rejected_wizard_answers_are_asked_again_with_the_reason() {
        let required = ScriptedPrompter::new(vec![text(""), text("x")]);
        assert_eq!(
            required_input(&required, "Vault secret name for API key:", None, None).unwrap(),
            "x"
        );
        let [first, second] = required.requests().try_into().unwrap();
        assert_eq!(first.question, "Vault secret name for API key:");
        assert_eq!(
            second.question,
            reask("This field is required.", "Vault secret name for API key:")
        );

        let counted = ScriptedPrompter::new(vec![text("abc"), text("7")]);
        assert_eq!(
            count_input(
                &counted,
                "Set chunk size:",
                1000,
                None,
                "Must be an integer."
            )
            .unwrap(),
            7
        );
        let [first, second] = counted.requests().try_into().unwrap();
        assert_eq!(first.question, "Set chunk size:");
        assert_eq!(first.default, Some(json!("1000")));
        assert_eq!(
            second.question,
            reask("Must be an integer.", "Set chunk size:")
        );
        assert_eq!(second.default, Some(json!("1000")));

        let host = ScriptedPrompter::new(vec![
            text(""),
            text("[::1]:6333"),
            text("   "),
            text("qdrant.local:6333"),
        ]);
        assert_eq!(ask_qdrant_host(&host).unwrap(), "qdrant.local:6333");
        let [first, second, third, fourth] = host.requests().try_into().unwrap();
        assert_eq!(first.question, "Host (e.g. qdrant.company.com:6333):");
        assert_eq!(
            second.question,
            "This field is required. Host (e.g. qdrant.company.com:6333):"
        );
        assert_eq!(
            third.question,
            "Bracketed IPv6 literals are not supported; use a hostname. Host (e.g. qdrant.company.com:6333):"
        );
        assert_eq!(
            fourth.question,
            "This field is required. Bracketed IPv6 literals are not supported; use a hostname. Host (e.g. qdrant.company.com:6333):"
        );
    }

    /// A select over described options hands back the value behind the
    /// chosen display line, and only a line that was offered.
    #[test]
    #[serial]
    fn select_option_maps_the_chosen_display_line_back_to_its_value() {
        let options = || {
            vec![
                SelectOption::new("a".to_string(), "first".to_string(), 2),
                SelectOption::new("bb".to_string(), String::new(), 2),
            ]
        };
        let chosen = ScriptedPrompter::new(vec![PromptAnswer::Selected("a  (first)".to_string())]);
        assert_eq!(select_option(&chosen, "Pick:", options()).unwrap(), "a");
        let [req] = chosen.requests().try_into().unwrap();
        assert_eq!(
            req.options,
            vec!["a  (first)".to_string(), "bb".to_string()]
        );

        let unknown = ScriptedPrompter::new(vec![PromptAnswer::Selected("c".to_string())]);
        let err = select_option(&unknown, "Pick:", options()).unwrap_err();
        assert_eq!(err.to_string(), "'c' is not one of the offered options");
    }

    #[test]
    fn attached_ragdata_serializes_driver_and_attached() {
        let mut data = RagData {
            driver: "qdrant".to_string(),
            attached: true,
            embedding_model: "text-embedding-3-small".to_string(),
            top_k: 5,
            ..Default::default()
        };
        data.driver_config
            .insert("host".into(), "localhost:6333".into());
        data.driver_config.insert("collection".into(), "c".into());
        data.driver_config
            .insert("api_key".into(), "{{QDRANT_API_KEY}}".into());
        data.validate().unwrap();
        let yaml = serde_yaml::to_string(&data).unwrap();
        assert!(yaml.contains("attached: true"));
        assert!(yaml.contains("driver: qdrant"));
        // The placeholder is what reaches disk — never a resolved secret.
        assert!(yaml.contains("{{QDRANT_API_KEY}}"));
    }

    const FAKE_SECRET: &str = "sk-live-fake-value-for-tests";

    fn attached_qdrant_data() -> RagData {
        let mut data = RagData {
            driver: "qdrant".to_string(),
            attached: true,
            embedding_model: "text-embedding-3-small".to_string(),
            top_k: 5,
            ..Default::default()
        };
        data.driver_config
            .insert("host".into(), "localhost:6333".into());
        data.driver_config.insert("collection".into(), "c".into());
        data.driver_config
            .insert("api_key".into(), "{{QDRANT_API_KEY}}".into());
        data
    }

    /// THE invariant behind `resolve_driver_config` returning a detached copy.
    ///
    /// `save()` serializes `self.data`, and `.set rag_top_k`, `.set
    /// rag_reranker_model` and every post-sync save call it. If load ever bakes
    /// the resolved credential into `data.driver_config`, the next trivial
    /// setting change writes the user's plaintext API key into the RAG's YAML
    /// file. The literal placeholder must also survive, because sandbox
    /// credential provisioning parses it back off disk.
    #[test]
    fn a_save_after_load_writes_the_placeholder_not_the_resolved_secret() {
        let dir = TempDir::new("driver-config-secret");
        let path = dir.path.join("kb.yaml");
        let data = attached_qdrant_data();

        // Exactly what `load_async` does with the parsed data.
        let resolved = resolve_driver_config_with(&data.driver_config, "kb", |value| {
            Ok((value.replace("{{QDRANT_API_KEY}}", FAKE_SECRET), vec![]))
        })
        .unwrap();
        assert_eq!(
            resolved["api_key"], FAKE_SECRET,
            "the live client still has to receive the real key"
        );
        assert_eq!(
            data.driver_config["api_key"], "{{QDRANT_API_KEY}}",
            "resolution must not mutate the RagData that save() serializes"
        );

        let rag = Rag {
            app_config: Arc::new(AppConfig::default()),
            name: "kb".to_string(),
            path: path.display().to_string(),
            embedding_model: Model::new("openai", "text-embedding-3-small"),
            bm25: data.build_bm25(),
            provider: Box::new(YamlProvider::from_data(&data)),
            node_to_docs: IndexMap::new(),
            data,
            last_sources: RwLock::new(None),
        };
        assert!(rag.save().unwrap());

        let on_disk = fs::read_to_string(&path).unwrap();
        assert!(
            on_disk.contains("{{QDRANT_API_KEY}}"),
            "sandbox provisioning parses this placeholder back off disk: {on_disk}"
        );
        assert!(
            !on_disk.contains(FAKE_SECRET),
            "a save after load leaked the plaintext secret to {}",
            path.display()
        );
    }

    /// Every value is interpolated, not just `api_key` — a credential-bearing
    /// field added later must not ship its raw placeholder to the server.
    #[test]
    fn resolution_covers_every_driver_config_value() {
        let mut driver_config = IndexMap::new();
        driver_config.insert("host".to_string(), "{{QDRANT_HOST}}".to_string());
        driver_config.insert("collection".to_string(), "c".to_string());
        driver_config.insert("api_key".to_string(), "{{QDRANT_API_KEY}}".to_string());

        let resolved = resolve_driver_config_with(&driver_config, "kb", |value| {
            let out = value
                .replace("{{QDRANT_HOST}}", "qdrant.internal:6333")
                .replace("{{QDRANT_API_KEY}}", FAKE_SECRET);
            Ok((out, vec![]))
        })
        .unwrap();

        assert_eq!(resolved["host"], "qdrant.internal:6333");
        assert_eq!(resolved["collection"], "c");
        assert_eq!(resolved["api_key"], FAKE_SECRET);
    }

    /// Missing secrets are reported together, deduplicated, and name the RAG.
    #[test]
    fn missing_secrets_fail_the_load_instead_of_resolving_to_empty() {
        let mut driver_config = IndexMap::new();
        driver_config.insert("host".to_string(), "{{QDRANT_HOST}}".to_string());
        driver_config.insert("api_key".to_string(), "{{QDRANT_API_KEY}}".to_string());

        let err = resolve_driver_config_with(&driver_config, "kb", |value| {
            // What `interpolate_secrets` really does for an absent secret: blank it
            // out and report the name rather than returning Err.
            Ok((
                String::new(),
                vec![value.trim_matches(['{', '}']).to_string()],
            ))
        })
        .expect_err("an empty API key must not be accepted as a successful load");

        let msg = err.to_string();
        assert!(msg.contains("kb"), "the RAG must be named: {msg}");
        assert!(msg.contains("QDRANT_HOST"), "got: {msg}");
        assert!(msg.contains("QDRANT_API_KEY"), "got: {msg}");
    }

    /// Only a genuine NotFound may trigger the attach wizard's "create it now?"
    /// offer. The vault is disabled wholesale inside a sandbox, where creating a
    /// secret is impossible — misreading that as "missing" would prompt for a
    /// value that cannot be stored and hide why.
    #[test]
    fn only_a_not_found_error_counts_as_a_missing_secret() {
        let not_found = anyhow::Error::new(SecretError::NotFound {
            key: "QDRANT_API_KEY".to_string(),
            provider: "local",
        });
        assert!(is_missing_secret(&not_found));

        let auth_failed = anyhow::Error::new(SecretError::AuthFailed {
            provider: "local",
            source: anyhow!("bad vault password"),
        });
        assert!(!is_missing_secret(&auth_failed));

        // What `Vault::get_secret` returns in sandbox mode: a plain anyhow error.
        let sandboxed = anyhow!("Vault management is disabled in sandbox mode.");
        assert!(!is_missing_secret(&sandboxed));
    }

    /// A qdrant RAG's vectors MUST survive serialization.
    ///
    /// `save()` omits vectors only for `driver == "duckdb"`. Qdrant must not join
    /// that guard: Cosine collections L2-normalize on write, so the YAML copy is
    /// the only place the unnormalized originals survive. This fails loudly the
    /// day someone "tidies" the guard into `matches!(driver, "duckdb" | "qdrant")`.
    #[test]
    fn save_round_trips_qdrant_vectors_intact() {
        let mut data = RagData {
            driver: "qdrant".to_string(),
            attached: true,
            embedding_model: "text-embedding-3-small".to_string(),
            top_k: 5,
            ..Default::default()
        };
        // Deliberately NOT unit-length: magnitude 5, so any normalization is visible.
        data.vectors.insert(DocumentId(0), vec![3.0, 0.0, 0.0, 4.0]);
        let yaml = serde_yaml::to_string(&data).unwrap();
        assert!(
            yaml.contains("vectors:"),
            "qdrant vectors must be serialized, not omitted"
        );
        let back: RagData = serde_yaml::from_str(&yaml).unwrap();
        assert_eq!(
            back.vectors.get(&DocumentId(0)),
            Some(&vec![3.0, 0.0, 0.0, 4.0]),
            "magnitudes must survive — Qdrant normalizes, the YAML copy must not"
        );
    }

    /// Renders a kit into a scratch dir and returns its text plus the parsed
    /// document. Parsing is not optional: a malformed document is otherwise
    /// only rejected by sbx at launch.
    fn render_rag_kit(
        host: &str,
        name: &str,
        api_key_env: Option<&str>,
        header_name: &str,
        value_format: &str,
    ) -> (String, serde_yaml::Value) {
        let dir = TempDir::new("kit");
        let yaml_path = dir.path.join(format!("{name}.yaml"));
        generate_rag_kit(
            &yaml_path,
            host,
            name,
            api_key_env,
            header_name,
            value_format,
        )
        .unwrap();
        let id = mcp_credentials::secret_service_id(name);
        let kit_dir = paths::rag_kit_dir(&dir.path, &id);
        let text = fs::read_to_string(kit_dir.join(format!("{}.yaml", paths::rag_kit_handle(&id))))
            .unwrap();
        let parsed = serde_yaml::from_str(&text).unwrap();
        (text, parsed)
    }

    fn allow_list(parsed: &serde_yaml::Value) -> Vec<String> {
        let policy = &parsed["capabilities"][0];
        assert_eq!(
            policy["type"].as_str(),
            Some(kit::CAP_NETWORK_POLICY),
            "the network policy leads the capability list"
        );
        policy["config"]["runtime"]["allow"]
            .as_sequence()
            .expect("a mixin without an allow list whitelists nothing")
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect()
    }

    fn credential_caps(parsed: &serde_yaml::Value) -> Vec<&serde_yaml::Value> {
        parsed["capabilities"]
            .as_sequence()
            .expect("a mixin with no capabilities declares nothing")
            .iter()
            .filter(|cap| cap["type"].as_str() == Some(kit::CAP_CREDENTIAL))
            .collect()
    }

    #[test]
    fn generated_rag_kit_carries_the_schema_envelope() {
        let (text, parsed) = render_rag_kit(
            "rag.example.com:6333",
            "company-docs",
            Some("COMPANY_DOCS_API_KEY"),
            "api-key",
            "%s",
        );

        assert_eq!(
            text.lines().next(),
            Some(kit::SYNTAX_LINE),
            "the syntax line must come first:\n{text}"
        );
        assert_eq!(parsed["schemaVersion"].as_str(), Some(kit::SCHEMA_VERSION));
        assert_eq!(parsed["kind"].as_str(), Some(kit::KIND_MIXIN));
        assert!(parsed.get("name").is_none(), "v2 `name` survived:\n{text}");
        assert_eq!(
            parsed["description"].as_str(),
            Some(
                "Auto-generated by the Coyote attach wizard for RAG 'company-docs'. Allows \
                 outbound traffic to its external vector store and declares the credential \
                 the sbx proxy injects into each request. Do not edit manually."
            )
        );

        assert_eq!(allow_list(&parsed), vec!["rag.example.com:6333"]);

        let credentials = credential_caps(&parsed);
        assert_eq!(credentials.len(), 1, "{text}");
        let credential = credentials[0];
        assert_eq!(credential["optional"].as_bool(), Some(true));
        assert_eq!(
            credential["config"]["service"].as_str(),
            Some("company-docs")
        );
        assert_eq!(credential["config"]["phase"].as_str(), Some("runtime"));
        let api_key = &credential["config"]["apiKey"];
        assert_eq!(api_key["name"].as_str(), Some("COMPANY_DOCS_API_KEY"));
        assert_eq!(api_key["proxyManaged"].as_bool(), Some(true));

        let inject = &api_key["inject"][0];
        assert_eq!(inject["domain"].as_str(), Some("rag.example.com:6333"));
        assert_eq!(inject["header"].as_str(), Some("api-key"));
        assert_eq!(inject["format"].as_str(), Some("%s"));
        assert!(inject.get("scheme").is_none());

        assert!(
            allow_list(&parsed).contains(&inject["domain"].as_str().unwrap().to_string()),
            "every inject domain must also appear in allow:\n{text}"
        );

        for dead in ["allowedDomains", "serviceDomains", "serviceAuth"] {
            assert!(!text.contains(dead), "v1 key '{dead}' survived:\n{text}");
        }
        assert!(
            parsed["network"].is_null(),
            "v1 top-level `network` survived:\n{text}"
        );
        assert!(
            parsed["environment"].is_null(),
            "v1 `environment.proxyManaged` survived:\n{text}"
        );
        assert!(
            parsed.get("permissions").is_none(),
            "v2 `permissions` survived:\n{text}"
        );
        assert!(
            parsed.get("credentials").is_none(),
            "v2 `credentials` survived:\n{text}"
        );
    }

    #[test]
    fn generated_rag_kit_allows_the_port_the_client_dials() {
        let cases = [
            // No scheme means http, and http means port 80 — normalize_base_url
            // does not silently append Qdrant's 6333.
            ("rag.example.com", "rag.example.com:80"),
            ("rag.example.com:7777", "rag.example.com:7777"),
            ("http://localhost:6333", "localhost:6333"),
            // https on the default port is the one bare-host case.
            ("https://xyz.cloud.qdrant.io", "xyz.cloud.qdrant.io"),
            (
                "https://xyz.cloud.qdrant.io:6333",
                "xyz.cloud.qdrant.io:6333",
            ),
        ];
        for (host, expected) in cases {
            let (_, parsed) = render_rag_kit(host, "docs", Some("DOCS_API_KEY"), "api-key", "%s");
            assert_eq!(
                allow_list(&parsed),
                vec![expected.to_string()],
                "host {host}"
            );
            let credentials = credential_caps(&parsed);
            assert_eq!(credentials.len(), 1, "host {host}");
            assert_eq!(
                credentials[0]["config"]["apiKey"]["inject"][0]["domain"].as_str(),
                Some(expected),
                "host {host}"
            );
        }
    }

    #[test]
    fn generated_rag_kit_spells_bearer_as_header_plus_format() {
        let (text, parsed) = render_rag_kit(
            "https://store.example.com",
            "docs",
            Some("DOCS_API_KEY"),
            "Authorization",
            "Bearer %s",
        );

        let inject = &credential_caps(&parsed)[0]["config"]["apiKey"]["inject"][0];

        assert_eq!(inject["header"].as_str(), Some("Authorization"));
        assert_eq!(inject["format"].as_str(), Some("Bearer %s"));
        assert!(inject.get("scheme").is_none(), "{text}");
    }

    #[test]
    fn generated_rag_kit_service_id_is_the_normalised_rag_name() {
        let (_, parsed) = render_rag_kit(
            "https://store.example.com",
            "My_Docs",
            Some("MY_DOCS_API_KEY"),
            "api-key",
            "%s",
        );

        let service = credential_caps(&parsed)[0]["config"]["service"].as_str();
        assert_eq!(
            service,
            Some(mcp_credentials::secret_service_id("My_Docs").as_str())
        );
        assert_eq!(service, Some("my-docs"));
    }

    #[test]
    fn generated_rag_kit_omits_credentials_when_there_is_no_api_key() {
        let (text, parsed) =
            render_rag_kit("https://store.example.com", "docs", None, "api-key", "%s");

        assert_eq!(allow_list(&parsed), vec!["store.example.com"]);
        assert!(
            credential_caps(&parsed).is_empty(),
            "no key means no credential declaration:\n{text}"
        );
        assert!(
            !text.contains(kit::CAP_CREDENTIAL),
            "no key means no credential declaration:\n{text}"
        );
    }

    #[test]
    fn generated_rag_kit_round_trips_through_kit_load_and_check_mixin() {
        let dir = TempDir::new("kit-load");
        generate_rag_kit(
            &dir.path.join("company-docs.yaml"),
            "https://store.example.com",
            "company-docs",
            Some("COMPANY_DOCS_API_KEY"),
            "api-key",
            "%s",
        )
        .unwrap();

        let kit = kit::load(&paths::rag_kit_dir(&dir.path, "company-docs")).unwrap();
        assert_eq!(kit.handle, "rag-company-docs");
        kit.check_mixin().unwrap();
        let credentials = credential_caps(&kit.doc);
        assert_eq!(credentials.len(), 1);
        assert_eq!(
            credentials[0]["description"].as_str(),
            Some("API key for the attached RAG 'company-docs'")
        );
    }

    #[test]
    fn generated_rag_kit_dir_is_derived_from_the_service_id() {
        let dir = TempDir::new("kit-id");
        generate_rag_kit(
            &dir.path.join("V2.Docs.yaml"),
            "https://store.example.com",
            "V2.Docs",
            Some("V2_DOCS_API_KEY"),
            "api-key",
            "%s",
        )
        .unwrap();

        let kit_file = dir
            .path
            .join("kits")
            .join("rag-v2-docs")
            .join("rag-v2-docs.yaml");
        assert!(kit_file.exists(), "missing {}", kit_file.display());
        // Nothing lands beside the RAG yaml except the kits dir; in
        // particular no flat sidecar file keyed on the raw RAG name.
        assert_eq!(listing(&dir.path), vec!["kits".to_string()]);
        assert_eq!(
            listing(&dir.path.join("kits")),
            vec!["rag-v2-docs".to_string()]
        );
        assert_eq!(
            listing(kit_file.parent().unwrap()),
            vec!["rag-v2-docs.yaml".to_string()]
        );

        let parsed: serde_yaml::Value =
            serde_yaml::from_str(&fs::read_to_string(&kit_file).unwrap()).unwrap();
        assert_eq!(
            credential_caps(&parsed)[0]["config"]["service"].as_str(),
            Some("v2-docs")
        );
    }

    #[test]
    fn generated_rag_kit_for_an_agent_scoped_rag_lives_beside_the_agent_yaml() {
        let dir = TempDir::new("kit-agent");
        let agent_dir = dir.path.join("agents").join("helper");
        fs::create_dir_all(&agent_dir).unwrap();
        generate_rag_kit(
            &agent_dir.join("docs.yaml"),
            "https://store.example.com",
            "docs",
            Some("DOCS_API_KEY"),
            "api-key",
            "%s",
        )
        .unwrap();

        let kit_dir = agent_dir.join("kits").join("rag-docs");
        assert!(kit_dir.join("rag-docs.yaml").exists());
        assert_eq!(kit::load(&kit_dir).unwrap().handle, "rag-docs");
    }

    #[test]
    fn generate_rag_kit_skips_a_name_with_no_handle_characters() {
        let dir = TempDir::new("kit-empty-id");
        generate_rag_kit(
            &dir.path.join("....yaml"),
            "https://store.example.com",
            "...",
            Some("API_KEY"),
            "api-key",
            "%s",
        )
        .unwrap();

        assert!(!dir.path.join("kits").exists());
    }

    #[test]
    fn generate_rag_kit_refuses_to_overwrite_a_kit_it_did_not_generate() {
        let dir = TempDir::new("kit-foreign");
        let kit_dir = dir.path.join("kits").join("rag-docs");
        let kit_file = kit_dir.join("rag-docs.yaml");
        fs::create_dir_all(&kit_dir).unwrap();
        let hand_written = format!(
            "{}\nschemaVersion: \"{}\"\nkind: {}\ndescription: my own kit\n",
            kit::SYNTAX_LINE,
            kit::SCHEMA_VERSION,
            kit::KIND_MIXIN
        );
        fs::write(&kit_file, &hand_written).unwrap();

        let err = generate_rag_kit(
            &dir.path.join("docs.yaml"),
            "https://store.example.com",
            "docs",
            Some("DOCS_API_KEY"),
            "api-key",
            "%s",
        )
        .unwrap_err();

        assert!(
            err.to_string().contains(&kit_dir.display().to_string()),
            "got: {err}"
        );
        assert_eq!(fs::read_to_string(&kit_file).unwrap(), hand_written);
    }

    #[test]
    fn generate_rag_kit_refuses_a_rag_name_that_collides_with_another_rags_kit() {
        let dir = TempDir::new("kit-collide");
        generate_rag_kit(
            &dir.path.join("V2.Docs.yaml"),
            "https://store.example.com",
            "V2.Docs",
            Some("V2_DOCS_API_KEY"),
            "api-key",
            "%s",
        )
        .unwrap();

        let err = generate_rag_kit(
            &dir.path.join("v2-docs.yaml"),
            "https://other.example.com",
            "v2-docs",
            Some("V2_DOCS_API_KEY"),
            "api-key",
            "%s",
        )
        .unwrap_err();

        assert!(err.to_string().contains("'v2-docs'"), "got: {err}");
        let kit_file = dir
            .path
            .join("kits")
            .join("rag-v2-docs")
            .join("rag-v2-docs.yaml");
        let parsed: serde_yaml::Value =
            serde_yaml::from_str(&fs::read_to_string(&kit_file).unwrap()).unwrap();
        assert_eq!(
            parsed["description"].as_str(),
            Some(rag_kit_description("V2.Docs").as_str()),
            "the first RAG's kit must survive"
        );
        assert_eq!(allow_list(&parsed), vec!["store.example.com"]);
    }

    #[test]
    fn generate_rag_kit_rewrites_its_own_kit_on_reattach() {
        let dir = TempDir::new("kit-reattach");
        for host in ["https://first.example.com", "https://second.example.com"] {
            generate_rag_kit(
                &dir.path.join("docs.yaml"),
                host,
                "docs",
                Some("DOCS_API_KEY"),
                "api-key",
                "%s",
            )
            .unwrap();
        }

        let kit_file = dir.path.join("kits").join("rag-docs").join("rag-docs.yaml");
        let parsed: serde_yaml::Value =
            serde_yaml::from_str(&fs::read_to_string(&kit_file).unwrap()).unwrap();
        assert_eq!(allow_list(&parsed), vec!["second.example.com"]);
    }

    #[test]
    fn generate_rag_kit_fills_an_empty_kit_dir() {
        let dir = TempDir::new("kit-empty-dir");
        let kit_dir = dir.path.join("kits").join("rag-docs");
        fs::create_dir_all(&kit_dir).unwrap();

        generate_rag_kit(
            &dir.path.join("docs.yaml"),
            "https://store.example.com",
            "docs",
            Some("DOCS_API_KEY"),
            "api-key",
            "%s",
        )
        .unwrap();

        assert!(kit_dir.join("rag-docs.yaml").exists());
    }

    #[test]
    fn generate_rag_kit_reclaims_a_dir_holding_only_a_stale_tmp_file() {
        let dir = TempDir::new("kit-stale-tmp");
        let kit_dir = dir.path.join("kits").join("rag-docs");
        fs::create_dir_all(&kit_dir).unwrap();
        fs::write(kit_dir.join(".rag-docs.yaml.tmp.1.0"), "partial").unwrap();

        generate_rag_kit(
            &dir.path.join("docs.yaml"),
            "https://store.example.com",
            "docs",
            Some("DOCS_API_KEY"),
            "api-key",
            "%s",
        )
        .unwrap();

        assert!(kit_dir.join("rag-docs.yaml").exists());
    }

    fn listing(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[cfg(unix)]
    struct RestorePerms(PathBuf);

    #[cfg(unix)]
    impl Drop for RestorePerms {
        fn drop(&mut self) {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
        }
    }

    /// Makes `dir` read-only, or returns false when permission bits cannot
    /// refuse a write here (root, or a filesystem that ignores them).
    #[cfg(unix)]
    fn make_read_only(dir: &Path) -> bool {
        use std::os::unix::fs::PermissionsExt;
        let uid = std::process::Command::new("id")
            .arg("-u")
            .output()
            .expect("id -u");
        if String::from_utf8_lossy(&uid.stdout).trim() == "0" {
            eprintln!("skipping: running as root, permission bits are bypassed");
            return false;
        }
        fs::set_permissions(dir, fs::Permissions::from_mode(0o555)).unwrap();
        let probe = dir.join(".write-probe");
        if fs::write(&probe, "x").is_ok() {
            let _ = fs::remove_file(&probe);
            fs::set_permissions(dir, fs::Permissions::from_mode(0o755)).unwrap();
            eprintln!("skipping: permission bits are not enforced here");
            return false;
        }
        true
    }

    /// An empty kit dir aborts discovery, so a render must never leave one
    /// behind, not even one it cannot write into.
    #[cfg(unix)]
    #[test]
    fn generate_rag_kit_replaces_an_empty_kit_dir_it_cannot_write_into() {
        let dir = TempDir::new("kit-ro-empty");
        let kit_dir = dir.path.join("kits").join("rag-docs");
        fs::create_dir_all(&kit_dir).unwrap();
        if !make_read_only(&kit_dir) {
            return;
        }
        let _restore = RestorePerms(kit_dir.clone());

        let result = generate_rag_kit(
            &dir.path.join("docs.yaml"),
            "https://store.example.com",
            "docs",
            Some("DOCS_API_KEY"),
            "api-key",
            "%s",
        );

        assert!(result.is_ok(), "{result:?}");
        assert_eq!(listing(&kit_dir), vec!["rag-docs.yaml".to_string()]);
        assert_eq!(listing(&dir.path), vec!["kits".to_string()]);
    }

    #[cfg(unix)]
    #[test]
    fn generate_rag_kit_failing_at_install_leaves_no_kit_dir_and_no_stage() {
        let dir = TempDir::new("kit-ro-kits");
        let kits = dir.path.join("kits");
        fs::create_dir_all(&kits).unwrap();
        if !make_read_only(&kits) {
            return;
        }
        let _restore = RestorePerms(kits.clone());
        let before = listing(&dir.path);

        let result = generate_rag_kit(
            &dir.path.join("docs.yaml"),
            "https://store.example.com",
            "docs",
            Some("DOCS_API_KEY"),
            "api-key",
            "%s",
        );

        assert!(result.is_err(), "{result:?}");
        assert!(!kits.join("rag-docs").exists());
        assert_eq!(listing(&kits), Vec::<String>::new());
        assert_eq!(listing(&dir.path), before);
    }

    #[test]
    fn check_rag_kit_slot_refuses_a_colliding_name_without_writing() {
        let dir = TempDir::new("kit-slot-collide");
        generate_rag_kit(
            &dir.path.join("V2.Docs.yaml"),
            "https://store.example.com",
            "V2.Docs",
            Some("V2_DOCS_API_KEY"),
            "api-key",
            "%s",
        )
        .unwrap();
        let kit_dir = dir.path.join("kits").join("rag-v2-docs");
        let kit_file = kit_dir.join("rag-v2-docs.yaml");
        let before = fs::read_to_string(&kit_file).unwrap();

        let yaml_path = dir.path.join("v2-docs.yaml");
        let err = check_rag_kit_slot(&yaml_path, "v2-docs").unwrap_err();

        assert!(
            err.to_string().contains(&kit_dir.display().to_string()),
            "got: {err}"
        );
        assert!(!yaml_path.exists(), "the check must not write the RAG yaml");
        assert_eq!(fs::read_to_string(&kit_file).unwrap(), before);
    }

    #[test]
    fn check_rag_kit_slot_is_ok_for_a_fresh_or_own_slot() {
        let dir = TempDir::new("kit-slot-ok");
        let yaml_path = dir.path.join("docs.yaml");
        check_rag_kit_slot(&yaml_path, "docs").unwrap();

        generate_rag_kit(
            &yaml_path,
            "https://store.example.com",
            "docs",
            Some("DOCS_API_KEY"),
            "api-key",
            "%s",
        )
        .unwrap();
        check_rag_kit_slot(&yaml_path, "docs").unwrap();

        check_rag_kit_slot(&dir.path.join("....yaml"), "...").unwrap();
    }

    #[test]
    fn attach_checks_the_kit_slot_before_saving_the_rag() {
        let source = include_str!("mod.rs");
        let start = source.find("pub async fn attach(").unwrap();
        let body = &source[start..];
        let body = &body[..body.find("pub async fn create(").unwrap()];
        let check = "check_rag_kit_slot(save_path";
        let save = "rag.save()?";
        assert_eq!(body.matches(check).count(), 1);
        assert_eq!(body.matches(save).count(), 1);
        assert!(
            body.find(check).unwrap() < body.find(save).unwrap(),
            "the kit slot must be checked before the RAG yaml is written"
        );
    }

    #[test]
    fn rag_kit_belongs_to_is_false_for_missing_unparsable_and_foreign_kits() {
        let dir = TempDir::new("kit-belongs");
        let kits = dir.path.join("kits");
        fs::create_dir_all(&kits).unwrap();

        assert!(!rag_kit_belongs_to(&kits.join("rag-missing"), "missing"));

        let file_at_dir = kits.join("rag-file");
        fs::write(&file_at_dir, "not a directory").unwrap();
        assert!(!rag_kit_belongs_to(&file_at_dir, "file"));

        let empty = kits.join("rag-empty");
        fs::create_dir_all(&empty).unwrap();
        assert!(rag_kit_belongs_to(&empty, "empty"));

        let stale_tmp = kits.join("rag-stale");
        fs::create_dir_all(&stale_tmp).unwrap();
        fs::write(stale_tmp.join(".rag-stale.yaml.tmp.123.0"), "partial").unwrap();
        assert!(rag_kit_belongs_to(&stale_tmp, "stale"));

        let os_metadata = kits.join("rag-meta");
        fs::create_dir_all(&os_metadata).unwrap();
        fs::write(os_metadata.join(".DS_Store"), "").unwrap();
        assert!(rag_kit_belongs_to(&os_metadata, "meta"));

        let dockerfile_only = kits.join("rag-dockerfile");
        fs::create_dir_all(&dockerfile_only).unwrap();
        fs::write(
            dockerfile_only.join("rag-dockerfile.dockerfile"),
            "FROM scratch",
        )
        .unwrap();
        assert!(!rag_kit_belongs_to(&dockerfile_only, "dockerfile"));

        let hidden_subdir = kits.join("rag-hidden");
        fs::create_dir_all(hidden_subdir.join(".hidden")).unwrap();
        assert!(!rag_kit_belongs_to(&hidden_subdir, "hidden"));

        let unparsable = kits.join("rag-bad");
        fs::create_dir_all(&unparsable).unwrap();
        fs::write(unparsable.join("rag-bad.yaml"), "description: [unclosed").unwrap();
        assert!(!rag_kit_belongs_to(&unparsable, "bad"));

        let foreign = kits.join("rag-foreign");
        fs::create_dir_all(&foreign).unwrap();
        fs::write(
            foreign.join("rag-foreign.yaml"),
            "description: my own kit\n",
        )
        .unwrap();
        assert!(!rag_kit_belongs_to(&foreign, "foreign"));

        generate_rag_kit(
            &dir.path.join("docs.yaml"),
            "https://store.example.com",
            "docs",
            Some("DOCS_API_KEY"),
            "api-key",
            "%s",
        )
        .unwrap();
        let generated = kits.join("rag-docs");
        assert!(rag_kit_belongs_to(&generated, "docs"));
        assert!(!rag_kit_belongs_to(&generated, "Docs"));

        // "docs'." normalises to the same handle as "docs"; the description
        // names the RAG verbatim, so the two kits are told apart.
        let quoted = TempDir::new("kit-belongs-quoted");
        generate_rag_kit(
            &quoted.path.join("docs'..yaml"),
            "https://store.example.com",
            "docs'.",
            Some("DOCS_API_KEY"),
            "api-key",
            "%s",
        )
        .unwrap();
        let quoted_kit = quoted.path.join("kits").join("rag-docs");
        assert!(rag_kit_belongs_to(&quoted_kit, "docs'."));
        assert!(!rag_kit_belongs_to(&quoted_kit, "docs"));

        // "docs'. ." renders a description whose opening sentence is exactly
        // the one for "docs"; only whole-string equality tells them apart.
        let spaced = TempDir::new("kit-belongs-spaced");
        generate_rag_kit(
            &spaced.path.join("docs'. ..yaml"),
            "https://store.example.com",
            "docs'. .",
            Some("DOCS_API_KEY"),
            "api-key",
            "%s",
        )
        .unwrap();
        let spaced_kit = spaced.path.join("kits").join("rag-docs");
        assert!(rag_kit_belongs_to(&spaced_kit, "docs'. ."));
        assert!(!rag_kit_belongs_to(&spaced_kit, "docs"));
    }

    #[test]
    fn rag_env_var_name_uppercases_and_underscores() {
        assert_eq!(rag_env_var_name("company-docs"), "COMPANY_DOCS_API_KEY");
        assert_eq!(rag_env_var_name("my rag"), "MY_RAG_API_KEY");
        assert_eq!(rag_env_var_name("docs"), "DOCS_API_KEY");
    }

    #[test]
    fn driver_auth_header_uses_a_bare_api_key_for_qdrant() {
        assert_eq!(driver_auth_header("qdrant"), ("api-key", "%s"));
        assert_eq!(
            driver_auth_header("something-else"),
            ("Authorization", "Bearer %s")
        );
    }

    #[test]
    fn attached_rag_citation_helpers_do_not_fall_back_to_the_empty_file_index() {
        let mut data = RagData {
            driver: "qdrant".to_string(),
            attached: true,
            embedding_model: "text-embedding-3-small".to_string(),
            top_k: 5,
            ..Default::default()
        };
        data.driver_config
            .insert("collection".into(), "company-kb".into());
        assert!(data.files.is_empty());

        assert_eq!(
            data.attached_source_label(),
            "[external collection: company-kb]"
        );

        // Degrades to a generic label rather than "unknown" when the collection
        // name is absent.
        data.driver_config.shift_remove("collection");
        assert_eq!(data.attached_source_label(), "[external collection]");
    }

    #[test]
    fn document_id_round_trip() {
        let id = DocumentId::new(5, 17);
        let (file, doc) = id.split();
        assert_eq!(file, 5);
        assert_eq!(doc, 17);
    }

    #[test]
    fn document_id_zero_zero() {
        let id = DocumentId::new(0, 0);
        let (file, doc) = id.split();
        assert_eq!(file, 0);
        assert_eq!(doc, 0);
    }

    #[test]
    fn document_id_large_values() {
        let id = DocumentId::new(1000, 9999);
        let (file, doc) = id.split();
        assert_eq!(file, 1000);
        assert_eq!(doc, 9999);
    }

    #[test]
    fn document_id_debug_format() {
        let id = DocumentId::new(3, 7);
        let formatted = format!("{id:?}");
        assert_eq!(formatted, "3-7");
    }

    #[test]
    fn document_id_equality() {
        let a = DocumentId::new(1, 2);
        let b = DocumentId::new(1, 2);
        assert_eq!(a, b);
    }

    #[test]
    fn document_id_inequality() {
        let a = DocumentId::new(1, 2);
        let b = DocumentId::new(1, 3);
        assert_ne!(a, b);
    }

    #[test]
    fn document_id_ordering() {
        let a = DocumentId::new(0, 1);
        let b = DocumentId::new(1, 0);
        assert!(a < b);
    }

    #[test]
    fn rag_document_new() {
        let doc = RagDocument::new("hello world");
        assert_eq!(doc.page_content, "hello world");
        assert!(doc.metadata.is_empty());
    }

    #[test]
    fn rag_document_default() {
        let doc = RagDocument::default();
        assert_eq!(doc.page_content, "");
        assert!(doc.metadata.is_empty());
    }

    #[test]
    fn rag_data_new_defaults() {
        let data = RagData::new(
            "model".into(),
            1000,
            20,
            None,
            5,
            None,
            GraphRagConfig::default(),
        );
        assert_eq!(data.embedding_model, "model");
        assert_eq!(data.chunk_size, 1000);
        assert_eq!(data.chunk_overlap, 20);
        assert_eq!(data.top_k, 5);
        assert!(data.reranker_model.is_none());
        assert!(data.files.is_empty());
        assert!(data.vectors.is_empty());
        assert!(data.document_paths.is_empty());
        assert_eq!(data.next_file_id, 0);
    }

    #[test]
    fn rag_data_iter_documents_yields_all_documents_in_file_order() {
        let mut data = RagData::new(
            "m".into(),
            100,
            10,
            None,
            5,
            None,
            GraphRagConfig::default(),
        );
        let file = RagFile {
            hash: "abc".into(),
            path: "test.txt".into(),
            documents: vec![RagDocument::new("first"), RagDocument::new("second")],
        };
        data.files.insert(0, file);

        let documents: Vec<_> = data
            .iter_documents()
            .map(|(id, doc)| (id, doc.page_content.as_str()))
            .collect();

        assert_eq!(
            documents,
            vec![
                (DocumentId::new(0, 0), "first"),
                (DocumentId::new(0, 1), "second"),
            ]
        );
    }

    #[test]
    fn rag_data_iter_documents_is_empty_without_files() {
        let data = RagData::new(
            "m".into(),
            100,
            10,
            None,
            5,
            None,
            GraphRagConfig::default(),
        );

        assert_eq!(data.iter_documents().count(), 0);
    }

    #[test]
    fn rag_data_iter_documents_ignores_vector_only_ids() {
        let mut data = RagData::new(
            "m".into(),
            100,
            10,
            None,
            5,
            None,
            GraphRagConfig::default(),
        );
        let file = RagFile {
            hash: "abc".into(),
            path: "test.txt".into(),
            documents: vec![RagDocument::new("only one")],
        };
        data.files.insert(0, file);
        data.vectors.insert(DocumentId::new(0, 5), vec![1.0]);

        let ids: Vec<_> = data.iter_documents().map(|(id, _)| id).collect();
        assert_eq!(ids, vec![DocumentId::new(0, 0)]);
    }

    #[test]
    fn rag_data_del_removes_files_and_vectors() {
        let mut data = RagData::new(
            "m".into(),
            100,
            10,
            None,
            5,
            None,
            GraphRagConfig::default(),
        );
        let file = RagFile {
            hash: "abc".into(),
            path: "test.txt".into(),
            documents: vec![RagDocument::new("doc")],
        };
        data.files.insert(0, file);
        let doc_id = DocumentId::new(0, 0);
        data.vectors.insert(doc_id, vec![0.1, 0.2, 0.3]);

        assert!(data.files.contains_key(&0));
        assert!(data.vectors.contains_key(&doc_id));

        data.del(vec![0]);

        assert!(!data.files.contains_key(&0));
        assert!(!data.vectors.contains_key(&doc_id));
    }

    #[test]
    fn rag_data_del_nonexistent_is_noop() {
        let mut data = RagData::new(
            "m".into(),
            100,
            10,
            None,
            5,
            None,
            GraphRagConfig::default(),
        );
        data.del(vec![99]);
        assert!(data.files.is_empty());
    }

    #[test]
    fn rag_data_add_inserts_files_and_vectors() {
        let mut data = RagData::new(
            "m".into(),
            100,
            10,
            None,
            5,
            None,
            GraphRagConfig::default(),
        );
        let file = RagFile {
            hash: "xyz".into(),
            path: "new.txt".into(),
            documents: vec![RagDocument::new("content")],
        };
        let doc_id = DocumentId::new(0, 0);
        let embeddings = vec![vec![0.5, 0.6, 0.7]];

        data.add(1, vec![(0, file)], vec![doc_id], embeddings);

        assert_eq!(data.next_file_id, 1);
        assert!(data.files.contains_key(&0));
        assert!(data.vectors.contains_key(&doc_id));
        assert_eq!(data.vectors[&doc_id], vec![0.5, 0.6, 0.7]);
    }

    #[test]
    fn rag_template_contains_placeholders() {
        assert!(RAG_TEMPLATE.contains("__CONTEXT__"));
        assert!(RAG_TEMPLATE.contains("__SOURCES__"));
        assert!(RAG_TEMPLATE.contains("__INPUT__"));
    }

    #[test]
    fn retrieved_context_cannot_place_an_image() {
        let context = format!("doc __INPUT__ text says [Image #1] and {IMAGE_SLOT} here");
        let input = format!("look {IMAGE_SLOT} now");

        let filled = fill_rag_template(RAG_TEMPLATE, &context, "src", &input);

        assert_eq!(filled.matches(IMAGE_SLOT).count(), 1);
        let context_at = filled
            .find("doc __INPUT__ text says [Image #1] and  here")
            .unwrap();
        assert!(filled.find(IMAGE_SLOT).unwrap() > context_at);
        assert!(filled.contains(&input));
    }

    #[test]
    fn search_query_drops_the_image_slots() {
        assert_eq!(search_query(&format!("foo{IMAGE_SLOT}bar")), "foobar");
    }

    #[test]
    fn get_separators_returns_language_specific() {
        let rs_seps = get_separators("rs");
        assert!(rs_seps.iter().any(|s| s.contains("fn ")));

        let py_seps = get_separators("py");
        assert!(py_seps.iter().any(|s| s.contains("def ")));

        let md_seps = get_separators("md");
        assert!(md_seps.iter().any(|s| s.contains("# ")));
    }

    #[test]
    fn get_separators_unknown_returns_defaults() {
        let seps = get_separators("xyz");
        assert_eq!(seps, DEFAULT_SEPARATORS.to_vec());
    }

    #[test]
    fn get_separators_all_known_extensions() {
        let known = [
            "c", "cc", "cpp", "go", "java", "js", "mjs", "cjs", "php", "proto", "py", "rst", "rb",
            "rs", "scala", "swift", "md", "mkd", "tex", "htm", "html", "sol",
        ];
        for ext in known {
            let seps = get_separators(ext);
            assert_ne!(
                seps,
                DEFAULT_SEPARATORS.to_vec(),
                "Extension '{ext}' should have language-specific separators"
            );
        }
    }

    #[test]
    fn rag_data_build_bm25_empty() {
        let data = RagData::new(
            "m".into(),
            100,
            10,
            None,
            5,
            None,
            GraphRagConfig::default(),
        );
        let engine = data.build_bm25();
        let results = engine.search("anything", 5);
        assert!(results.is_empty());
    }

    #[test]
    fn rag_data_build_bm25_finds_documents() {
        let mut data = RagData::new(
            "m".into(),
            100,
            10,
            None,
            5,
            None,
            GraphRagConfig::default(),
        );
        let file = RagFile {
            hash: "h".into(),
            path: "test.txt".into(),
            documents: vec![
                RagDocument::new("rust programming language"),
                RagDocument::new("python scripting language"),
            ],
        };
        data.files.insert(0, file);

        let engine = data.build_bm25();
        let results = engine.search("rust", 5);
        assert!(!results.is_empty());
        let top = &results[0];
        let (file_idx, doc_idx) = top.document.id.split();
        assert_eq!(file_idx, 0);
        assert_eq!(doc_idx, 0);
    }

    #[test]
    fn rag_data_del_removes_graph_entities() {
        use super::graph::{ExtractedEntity, ExtractionResult};
        let mut data = RagData::new(
            "m".into(),
            100,
            10,
            None,
            5,
            None,
            GraphRagConfig::default(),
        );
        let file = RagFile {
            hash: "abc".into(),
            path: "test.txt".into(),
            documents: vec![RagDocument::new("Python is great")],
        };
        data.files.insert(0, file);
        let doc_id = DocumentId::new(0, 0);
        data.knowledge_graph.merge(
            doc_id,
            ExtractionResult {
                entities: vec![ExtractedEntity {
                    name: "Python".to_string(),
                    entity_type: "TECHNOLOGY".to_string(),
                    description: None,
                }],
                relationships: vec![],
            },
        );
        assert!(
            data.knowledge_graph.entity_index.contains_key("python"),
            "entity should exist before del"
        );
        data.del(vec![0]);
        assert!(
            !data.knowledge_graph.entity_index.contains_key("python"),
            "entity should be removed after del"
        );
    }

    #[test]
    fn reciprocal_rank_fusion_empty_lists() {
        let result = reciprocal_rank_fusion(vec![], vec![], 5);
        assert!(result.is_empty(), "empty input should produce empty output");
    }

    #[test]
    fn reported_usage_wins_and_the_estimate_is_only_a_fallback() {
        let reported = TokenUsage {
            input_tokens: Some(7),
            ..Default::default()
        };
        let (usage, estimated) = reported_or_estimated(Some(reported), || {
            panic!("the estimate must not run when usage was reported")
        });
        assert_eq!(usage.input_tokens, Some(7));
        assert!(!estimated);

        let data = EmbeddingsData::new(vec!["dimension probe".into()], false);
        let (usage, estimated) = reported_or_estimated(None, || data.estimated_usage());
        assert_eq!(usage.input_tokens, data.estimated_usage().input_tokens);
        assert!(usage.input_tokens.is_some_and(|tokens| tokens > 0));
        assert!(estimated);
    }

    #[test]
    fn reciprocal_rank_fusion_deduplicates_across_signals() {
        let doc_a = DocumentId::new(0, 0);
        let doc_b = DocumentId::new(0, 1);
        let result = reciprocal_rank_fusion(
            vec![vec![doc_a, doc_b], vec![doc_a, doc_b]],
            vec![1.0, 1.0],
            5,
        );
        let unique: std::collections::HashSet<_> = result.iter().collect();
        assert_eq!(
            unique.len(),
            result.len(),
            "each document should appear at most once"
        );
        assert_eq!(result.len(), 2);
    }

    #[test]
    fn reciprocal_rank_fusion_respects_top_k() {
        let docs: Vec<DocumentId> = (0..10).map(|i| DocumentId::new(0, i)).collect();
        let result = reciprocal_rank_fusion(vec![docs], vec![1.0], 3);
        assert_eq!(result.len(), 3, "result should be capped at top_k=3");
    }

    #[test]
    fn reciprocal_rank_fusion_weights_affect_ranking() {
        let doc_a = DocumentId::new(0, 0);
        let doc_b = DocumentId::new(0, 1);
        let result = reciprocal_rank_fusion(
            vec![vec![doc_a, doc_b], vec![doc_b, doc_a]],
            vec![10.0, 1.0],
            2,
        );
        assert_eq!(
            result[0], doc_a,
            "higher-weight signal's top doc should rank first"
        );
    }

    #[test]
    fn merge_vector_results_empty_input() {
        let result = merge_vector_results(vec![]);

        assert!(result.is_empty(), "empty input should produce empty output");
    }

    #[test]
    fn merge_vector_results_keeps_best_score_per_document() {
        let doc = DocumentId::new(0, 0);

        let result = merge_vector_results(vec![(doc, 0.2), (doc, 0.9)]);

        assert_eq!(result.len(), 1, "a document must not be double-counted");
        assert_eq!(result[0].0, doc);
        assert_eq!(
            result[0].1, 0.9,
            "dedup must keep the highest score, not the first seen"
        );
    }

    #[test]
    fn merge_vector_results_sorts_globally_by_descending_score() {
        let doc_a = DocumentId::new(0, 0);
        let doc_b = DocumentId::new(1, 0);
        let doc_c = DocumentId::new(2, 0);

        let result = merge_vector_results(vec![(doc_a, 0.5), (doc_c, 0.9), (doc_b, 0.1)]);
        let ids: Vec<DocumentId> = result.iter().map(|(id, _)| *id).collect();

        assert_eq!(ids, vec![doc_c, doc_a, doc_b]);
    }

    #[test]
    fn merge_vector_results_does_not_truncate() {
        let input: Vec<(DocumentId, f32)> = (0..10)
            .map(|i| (DocumentId::new(i, 0), i as f32 / 10.0))
            .collect();

        let result = merge_vector_results(input);

        assert_eq!(
            result.len(),
            10,
            "merging must not cap the pool; truncation belongs to reciprocal_rank_fusion"
        );
    }

    fn hash_skip_fixture() -> (IndexMap<FileId, RagFile>, IndexMap<String, Vec<FileId>>) {
        let mut files: IndexMap<FileId, RagFile> = Default::default();
        files.insert(
            7,
            RagFile {
                hash: "abc".into(),
                path: "test.txt".into(),
                documents: vec![RagDocument::new("unchanged")],
            },
        );
        let mut to_deleted: IndexMap<String, Vec<FileId>> = Default::default();
        to_deleted.insert("abc".into(), vec![7]);
        (files, to_deleted)
    }

    #[test]
    fn force_reingest_re_embeds_hash_identical_files() {
        let (files, to_deleted) = hash_skip_fixture();

        assert_eq!(
            find_hash_skip(true, &to_deleted, &files, "abc", "test.txt"),
            None,
            "a forced re-ingest must not skip an unchanged file"
        );
    }

    #[test]
    fn refresh_without_force_still_hash_skips() {
        let (files, to_deleted) = hash_skip_fixture();

        assert_eq!(
            find_hash_skip(false, &to_deleted, &files, "abc", "test.txt"),
            Some((0, 7)),
            "an unchanged file should be skipped and un-marked for deletion"
        );
    }

    #[test]
    fn find_hash_skip_returns_none_on_path_change() {
        let (files, to_deleted) = hash_skip_fixture();

        assert_eq!(
            find_hash_skip(false, &to_deleted, &files, "abc", "moved.txt"),
            None
        );
        assert_eq!(
            find_hash_skip(true, &to_deleted, &files, "abc", "moved.txt"),
            None
        );
    }

    #[test]
    fn ragdata_new_has_yaml_driver_and_not_attached() {
        let data = RagData::new(
            "text-embedding-3-small".to_string(),
            1024,
            50,
            None,
            5,
            None,
            GraphRagConfig::default(),
        );

        assert_eq!(data.driver, "yaml");
        assert!(!data.attached);
    }

    #[test]
    fn ragdata_deserializes_without_driver_field() {
        let yaml = "
embedding_model: text-embedding-3-small
chunk_size: 1024
chunk_overlap: 50
top_k: 5
next_file_id: 0
document_paths: []
files: {}
vectors: {}
";

        let data: RagData = serde_yaml::from_str(yaml).unwrap();

        assert_eq!(data.driver, "yaml");
        assert!(!data.attached);
    }

    #[test]
    fn ragdata_round_trips_driver_and_attached() {
        let mut data = RagData::new(
            "text-embedding-3-small".to_string(),
            1024,
            50,
            None,
            5,
            None,
            GraphRagConfig::default(),
        );
        data.driver = "qdrant".to_string();
        data.attached = true;

        let yaml = serde_yaml::to_string(&data).unwrap();
        let restored: RagData = serde_yaml::from_str(&yaml).unwrap();

        assert_eq!(restored.driver, "qdrant");
        assert!(restored.attached);
    }

    #[test]
    fn ragdata_validate_rejects_yaml_attached() {
        let mut data = RagData::new(
            "m".into(),
            1024,
            50,
            None,
            5,
            None,
            GraphRagConfig::default(),
        );
        data.attached = true;

        let err = data.validate().unwrap_err().to_string();

        assert!(err.contains("cannot be attached"), "got: {err}");
    }

    #[test]
    fn ragdata_validate_accepts_qdrant_attached() {
        let mut data = RagData::new(
            "m".into(),
            1024,
            50,
            None,
            5,
            None,
            GraphRagConfig::default(),
        );
        data.driver = "qdrant".to_string();
        data.attached = true;

        assert!(data.validate().is_ok());
    }

    #[test]
    fn ragdata_validate_rejects_zero_top_k_from_a_truncated_yaml() {
        let yaml = "
embedding_model: text-embedding-3-small
chunk_size: 1024
chunk_overlap: 50
";
        let data: RagData = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(data.top_k, 0, "a missing top_k must default to 0");
        let err = data.validate().unwrap_err().to_string();
        assert!(err.contains("top_k must be >= 1"), "got: {err}");
    }

    #[test]
    fn ragdata_validate_rejects_zero_chunk_size_when_not_attached() {
        let yaml = "
embedding_model: text-embedding-3-small
top_k: 5
";
        let data: RagData = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(data.chunk_size, 0);
        let err = data.validate().unwrap_err().to_string();
        assert!(err.contains("chunk_size must be >= 1"), "got: {err}");
    }

    #[test]
    fn ragdata_validate_allows_zero_chunk_size_when_attached() {
        let yaml = "
driver: qdrant
attached: true
embedding_model: text-embedding-3-small
top_k: 5
";
        let data: RagData = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(data.chunk_size, 0);
        assert!(data.validate().is_ok());
    }

    #[test]
    fn ragdata_validate_rejects_overlap_not_less_than_chunk_size() {
        let data = RagData::new(
            "m".into(),
            100,
            100,
            None,
            5,
            None,
            GraphRagConfig::default(),
        );
        let err = data.validate().unwrap_err().to_string();
        assert!(err.contains("chunk_overlap"), "got: {err}");
    }
}
