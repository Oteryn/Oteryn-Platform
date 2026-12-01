//! Resolves Wiki destinations for keys already visible in an Atlas publication.
use std::{
    collections::{HashMap, HashSet},
    future::Future,
    pin::Pin,
    sync::Arc,
};

use axum::Extension;
use uuid::Uuid;

type Links = HashMap<String, String>;
type Resolver = dyn Fn(String, &'static str, Uuid, HashSet<String>) -> Pin<Box<dyn Future<Output = Links> + Send>>
    + Send
    + Sync;

#[derive(Clone, Default)]
pub struct WikiEntityLinks(Option<Arc<Resolver>>);

impl std::fmt::Debug for WikiEntityLinks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WikiEntityLinks").finish_non_exhaustive()
    }
}

impl WikiEntityLinks {
    pub fn new<F, Fut>(resolve: F) -> Self
    where
        F: Fn(String, &'static str, Uuid, HashSet<String>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Links> + Send + 'static,
    {
        Self(Some(Arc::new(move |lang, kind, version, keys| {
            Box::pin(resolve(lang, kind, version, keys))
        })))
    }

    pub(crate) async fn resolve<'a>(
        wiki: Option<Extension<Self>>,
        lang: &str,
        kind: &'static str,
        version: Uuid,
        keys: impl Iterator<Item = &'a str>,
    ) -> Links {
        let Some(Extension(Self(Some(resolve)))) = wiki else {
            return HashMap::new();
        };
        let keys: HashSet<_> = keys.map(str::to_owned).collect();
        if keys.is_empty() {
            return HashMap::new();
        }
        resolve(lang.to_owned(), kind, version, keys).await
    }
}
