//! The embedding model, held in memory only while it is needed.
//!
//! The model takes about 200 MB. It is loaded on a background thread when a search needs it and
//! dropped after a few idle minutes. All projects share one copy on disk.

use model::{TextEmbedding, load};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

const IDLE: Duration = Duration::from_secs(120);

#[derive(Default)]
enum State {
    #[default]
    Unloaded,
    Loading,
    Ready(Box<TextEmbedding>, Instant),
    /// Not retried in this session.
    Failed(String),
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    changed: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Clones share the loaded model.
#[derive(Clone, Default)]
pub struct Embedder(Arc<Shared>);

#[cfg(not(all(target_os = "macos", target_arch = "x86_64")))]
mod model {
    pub use fastembed::TextEmbedding;
    use fastembed::{EmbeddingModel, InitOptions};

    pub fn load() -> anyhow::Result<TextEmbedding> {
        let mut options =
            InitOptions::new(EmbeddingModel::BGESmallENV15).with_show_download_progress(false);
        // The library's default is a directory inside the current project.
        if std::env::var_os("FASTEMBED_CACHE_DIR").is_none() {
            options = options.with_cache_dir(crate::config::get_data_dir()?.join("models"));
        }
        TextEmbedding::try_new(options)
    }
}

/// ONNX Runtime has no prebuilt library for Intel Macs, so there is never a model.
#[cfg(all(target_os = "macos", target_arch = "x86_64"))]
mod model {
    pub enum TextEmbedding {}

    impl TextEmbedding {
        pub fn embed(&mut self, _: &[&str], _: Option<usize>) -> anyhow::Result<Vec<Vec<f32>>> {
            match *self {}
        }
    }

    pub fn load() -> anyhow::Result<TextEmbedding> {
        anyhow::bail!("there is none for Intel Macs")
    }
}

impl Embedder {
    /// Start loading the model unless that has happened already.
    pub fn prepare(&self) {
        let mut state = self.0.lock();
        if !matches!(*state, State::Unloaded) {
            return;
        }
        *state = State::Loading;
        let shared = Arc::downgrade(&self.0);
        std::thread::spawn(move || {
            let loaded = match load() {
                Ok(model) => State::Ready(Box::new(model), Instant::now()),
                Err(e) => {
                    tracing::warn!("Semantic memory uses keywords only: {e:#}");
                    State::Failed(format!("{e:#}"))
                }
            };
            if let Some(shared) = shared.upgrade() {
                *shared.lock() = loaded;
                shared.changed.notify_all();
            }
            // Wait until nobody has used the model for a while, or nobody is left to use it.
            while let Some(shared) = shared.upgrade() {
                let mut state = shared.lock();
                match &*state {
                    State::Ready(_, used) if used.elapsed() < IDLE => {}
                    State::Ready(..) => {
                        *state = State::Unloaded;
                        return;
                    }
                    _ => return,
                }
                drop(state);
                drop(shared);
                std::thread::sleep(Duration::from_secs(5));
            }
        });
    }

    /// Embed `texts`, waiting up to `patience` for the model to load.
    pub fn embed(&self, texts: &[&str], patience: Duration) -> anyhow::Result<Vec<Vec<f32>>> {
        self.prepare();
        let (mut state, _) = self
            .0
            .changed
            .wait_timeout_while(self.0.lock(), patience, |s| matches!(s, State::Loading))
            .unwrap_or_else(|e| e.into_inner());
        match &mut *state {
            State::Ready(model, used) => {
                let vectors = model.embed(texts, None);
                *used = Instant::now();
                vectors
            }
            State::Failed(reason) => {
                anyhow::bail!("the embedding model is not available: {reason}")
            }
            _ => anyhow::bail!("the embedding model is still loading"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    fn without_a_model_the_search_is_told_at_once() {
        let error = Embedder::default().embed(&["x"], Duration::from_secs(60));
        assert!(error.unwrap_err().to_string().contains("not available"));
    }

    /// The real model, which the other tests replace by keyword search.
    #[test]
    #[ignore = "downloads the 128 MB embedding model"]
    fn the_real_model_ranks_by_meaning() {
        let embedder = Embedder::default();
        let texts = [
            "How do I sign in to the service?",
            "Users log in with a password and a one-time code.",
            "The build fails because a semicolon is missing.",
        ];
        let vectors = embedder.embed(&texts, Duration::from_secs(300)).unwrap();
        assert!(vectors.iter().all(|v| v.len() == 384));
        let similarity = |a: &[f32], b: &[f32]| a.iter().zip(b).map(|(x, y)| x * y).sum::<f32>();
        assert!(similarity(&vectors[0], &vectors[1]) > similarity(&vectors[0], &vectors[2]));
    }
}
