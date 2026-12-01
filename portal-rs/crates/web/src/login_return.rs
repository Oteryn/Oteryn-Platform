//! Carry a native OAuth continuation explicitly through a login or signup tab.
use axum::{extract::Query, http::Uri};
use oteryn_gameauth::oauth::{Config, browser_attempt};
use serde::Deserialize;
use sqlx::types::Uuid;

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
pub struct LoginReturn {
    pub oauth_attempt: Option<Uuid>,
}

impl LoginReturn {
    pub fn from_uri(uri: &Uri) -> Self {
        if Config::from_env().enabled {
            Query::<Self>::try_from_uri(uri)
                .map(|Query(selection)| selection)
                .unwrap_or_default()
        } else {
            Self::default()
        }
    }

    pub fn query(self) -> String {
        self.oauth_attempt
            .map(|id| format!("?oauth_attempt={id}"))
            .unwrap_or_default()
    }

    pub fn destination(self, lang: &str) -> Option<String> {
        self.oauth_attempt.map(|id| {
            format!(
                "{}?oauth_attempt={id}&lang={lang}",
                browser_attempt::CONTINUE
            )
        })
    }
}
