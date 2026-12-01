//! Link eligibility supplied by the mounted Wiki entity reader.
use axum::Extension;
use std::{collections::BTreeSet, fmt, future::Future, pin::Pin, sync::Arc};

type Lookup = dyn Fn(&'static str, BTreeSet<String>) -> Pin<Box<dyn Future<Output = BTreeSet<String>> + Send>>
    + Send
    + Sync;

#[derive(Clone, Default)]
pub struct WikiLinks(Option<Arc<Lookup>>);

impl fmt::Debug for WikiLinks {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WikiLinks")
            .field("enabled", &self.0.is_some())
            .finish()
    }
}

impl WikiLinks {
    pub fn new<F, Fut>(lookup: F) -> Self
    where
        F: Fn(&'static str, BTreeSet<String>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = BTreeSet<String>> + Send + 'static,
    {
        Self(Some(Arc::new(move |kind, keys| {
            Box::pin(lookup(kind, keys))
        })))
    }

    pub(crate) async fn available<'a>(
        links: Option<Extension<Self>>,
        kind: &'static str,
        keys: impl IntoIterator<Item = &'a str>,
    ) -> BTreeSet<String> {
        let Some(Extension(Self(Some(lookup)))) = links else {
            return BTreeSet::new();
        };
        lookup(kind, keys.into_iter().map(str::to_owned).collect()).await
    }
}
