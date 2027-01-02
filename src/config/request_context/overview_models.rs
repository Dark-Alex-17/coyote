//! What the models pop-up lists, read from the context.

use super::RequestContext;
use crate::client::oauth::{list_oauth_capable_clients, load_oauth_tokens};
use crate::client::{Model, ModelType, list_models};

impl RequestContext {
    /// The chat models `.model` offers, in the order its completion
    /// lists them.
    pub(crate) fn chat_models(&self) -> Vec<Model> {
        list_models(&self.app.config, ModelType::Chat)
            .into_iter()
            .cloned()
            .collect()
    }

    /// What `.model` changes the model of, as `session 'name'`, `agent
    /// 'name'` or `role 'name'`, in the order `current_model` reads them;
    /// `None` when it changes the context's own model.
    pub(crate) fn model_switch_scope(&self) -> Option<String> {
        if let Some(session) = &self.session {
            Some(format!("session '{}'", session.name()))
        } else if let Some(agent) = &self.agent {
            Some(format!("agent '{}'", agent.name()))
        } else {
            self.role
                .as_ref()
                .map(|role| format!("role '{}'", role.name()))
        }
    }

    /// The clients set up to sign in with OAuth that hold no saved token.
    pub(crate) fn clients_needing_sign_in(&self) -> Vec<String> {
        list_oauth_capable_clients(&self.app.config.clients)
            .into_iter()
            .filter(|client| load_oauth_tokens(client).is_none())
            .collect()
    }
}
