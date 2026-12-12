//! The next-prompt suggestion in the chat: asked for in the background after
//! each answer or agent report, shown in the empty input, taken with Tab.
//! The engine side is `omx_core::suggest`.

use std::path::PathBuf;
use std::sync::Arc;

use omx_core::config::Config;
use omx_core::llm::{Message, Provider};
use omx_core::providers::Cooldowns;
use omx_core::security::SecretMask;
use omx_core::store::Store;
use omx_core::{suggest, usage};
use tokio::sync::oneshot;

/// What a suggestion call needs: the chat's model setup and where usage goes.
#[derive(Clone)]
pub struct HintEnv {
    pub provider: Arc<dyn Provider>,
    pub cooldowns: Cooldowns,
    pub config: Config,
    pub mask: SecretMask,
    pub db: PathBuf,
    pub session_id: String,
    pub project_key: String,
}

#[derive(Default)]
pub struct Hints {
    pending: Option<oneshot::Receiver<Option<String>>>,
    current: Option<String>,
    mode_auto: bool,
}

impl Hints {
    /// Ask for a new suggestion; the one shown goes away until it comes.
    /// Nothing is asked when settings.suggest is off.
    pub fn ask(&mut self, env: &HintEnv, history: &[Message], agents: String) {
        if self.mode_auto {
            return;
        }
        self.current = None;
        if !env.config.settings.suggest || env.config.routing.simple.is_empty() {
            self.pending = None;
            return;
        }
        let (tx, rx) = oneshot::channel();
        // a newer ask replaces an older one: its answer is dropped
        self.pending = Some(rx);
        let env = env.clone();
        let history = history.to_vec();
        tokio::spawn(async move {
            let model = env.config.routing.simple.clone();
            let s = suggest::suggest(
                env.provider.as_ref(),
                &env.cooldowns,
                &model,
                &env.mask,
                &history,
                &agents,
            )
            .await;
            if let Some(u) = s.usage
                && let Ok(store) = Store::open(&env.db)
            {
                let _ = usage::record(
                    &store,
                    &env.config,
                    &usage::Call {
                        session: &env.session_id,
                        project: &env.project_key,
                        task_id: None,
                        role: suggest::ROLE,
                        model: &s.model,
                        usage: u,
                        duration_ms: Some(s.ms),
                        estimated: false,
                    },
                );
            }
            let _ = tx.send(s.text);
        });
    }

    /// Take in an answer that came; true when the suggestion changed.
    pub fn poll(&mut self) -> bool {
        let Some(rx) = &mut self.pending else {
            return false;
        };
        match rx.try_recv() {
            Ok(text) => {
                self.pending = None;
                self.current = text;
                self.current.is_some()
            }
            Err(oneshot::error::TryRecvError::Empty) => false,
            Err(oneshot::error::TryRecvError::Closed) => {
                self.pending = None;
                false
            }
        }
    }

    pub fn offer_mode_auto(&mut self) {
        self.clear();
        self.mode_auto = true;
        self.current = Some("/mode auto".into());
    }

    pub fn dismiss_mode_auto(&mut self) {
        if self.mode_auto {
            self.clear();
        }
    }

    /// The suggestion to show, if any.
    pub fn current(&self) -> Option<&str> {
        self.current.as_deref()
    }

    /// Drop the suggestion and any answer on its way (a message was sent).
    pub fn clear(&mut self) {
        self.mode_auto = false;
        self.current = None;
        self.pending = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use omx_core::llm::mock::MockProvider;

    fn env(p: Arc<MockProvider>, on: bool) -> (HintEnv, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("omx.db");
        Store::open(&db).unwrap();
        let mut config = Config::default();
        config.routing.simple = "s".into();
        config.routing.complex = "c".into();
        config.settings.suggest = on;
        (
            HintEnv {
                provider: p,
                cooldowns: Cooldowns::new(),
                config,
                mask: SecretMask::default(),
                db,
                session_id: "sess".into(),
                project_key: "proj".into(),
            },
            dir,
        )
    }

    async fn settle(h: &mut Hints) -> bool {
        for _ in 0..200 {
            if h.poll() {
                return true;
            }
            if h.pending.is_none() {
                return false;
            }
            tokio::task::yield_now().await;
        }
        false
    }

    #[tokio::test]
    async fn a_suggestion_arrives_and_its_cost_is_recorded() {
        let p = Arc::new(MockProvider::new());
        p.text("s", "Run the tests to check the fix");
        let (e, _dir) = env(p.clone(), true);
        let mut h = Hints::default();
        h.ask(&e, &[Message::user("fix it")], String::new());
        assert!(settle(&mut h).await);
        assert_eq!(h.current(), Some("Run the tests to check the fix"));
        let store = Store::open(&e.db).unwrap();
        let rows = usage::read_entries(&store, Some("proj"), 0.0).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].role, suggest::ROLE);
        assert_eq!(rows[0].session, "sess");
        h.clear();
        assert_eq!(h.current(), None);
    }

    #[tokio::test]
    async fn off_means_no_call() {
        let p = Arc::new(MockProvider::new());
        let (e, _dir) = env(p.clone(), false);
        let mut h = Hints::default();
        h.ask(&e, &[Message::user("fix it")], String::new());
        assert!(!settle(&mut h).await);
        assert!(p.calls().is_empty());
    }
}
