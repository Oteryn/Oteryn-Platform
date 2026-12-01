//! Shared parsing for browser routes that read session credentials directly.
use sqlx::types::Uuid;
pub const PRIMARY: &str = "__Host-oteryn_session";
pub const GUEST: &str = "__Host-oteryn_session_guest_";
pub const AUTH: &str = "__Host-oteryn_session_auth_";
pub const LOGOUT: &str = "__Host-oteryn_session_logout_";

#[derive(Clone, Copy)]
pub struct Credential<'a> {
    pub name: &'a str,
    pub raw: &'a str,
    pub order: Option<Uuid>,
}

#[derive(Debug, Default)]
pub struct Cookies<'a> {
    pub legacy: Option<Credential<'a>>,
    pub auth: Option<Credential<'a>>,
    pub guest: Option<Credential<'a>>,
    pub logout: Option<Uuid>,
    pub ordered: Vec<Credential<'a>>,
}

#[derive(Debug, Clone, Copy)]
pub struct InvalidCookie;

pub fn valid_token(raw: &str) -> bool {
    raw.len() == 64
        && raw
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

pub fn pairs<'a>(
    headers: impl Iterator<Item = &'a str>,
) -> impl Iterator<Item = (&'a str, &'a str)> {
    headers
        .flat_map(|line| line.split(';'))
        .filter_map(|part| part.trim().split_once('='))
}

impl<'a> Cookies<'a> {
    pub fn parse(pairs: impl Iterator<Item = (&'a str, &'a str)>) -> Result<Self, InvalidCookie> {
        let mut cookies = Self::default();
        let mut seen = std::collections::HashSet::new();
        for (name, raw) in pairs {
            if name == PRIMARY {
                if cookies.legacy.is_some() || !valid_token(raw) {
                    return Err(InvalidCookie);
                }
                cookies.legacy = Some(Credential {
                    name,
                    raw,
                    order: None,
                });
                continue;
            }
            let (suffix, target) = if let Some(suffix) = name.strip_prefix(AUTH) {
                (suffix, &mut cookies.auth)
            } else if let Some(suffix) = name.strip_prefix(GUEST) {
                (suffix, &mut cookies.guest)
            } else if let Some(suffix) = name.strip_prefix(LOGOUT) {
                let order = parse_order(suffix)?;
                if raw != "1" || !seen.insert(name) {
                    return Err(InvalidCookie);
                }
                cookies.logout = cookies.logout.max(Some(order));
                cookies.ordered.push(Credential {
                    name,
                    raw,
                    order: Some(order),
                });
                continue;
            } else {
                continue;
            };
            let order = parse_order(suffix)?;
            if !valid_token(raw) || !seen.insert(name) {
                return Err(InvalidCookie);
            }
            let credential = Credential {
                name,
                raw,
                order: Some(order),
            };
            cookies.ordered.push(credential);
            if target.is_none_or(|current| current.order < credential.order) {
                *target = Some(credential);
            }
        }
        Ok(cookies)
    }

    pub fn authenticated(&self) -> Option<Credential<'a>> {
        match self.auth {
            Some(auth) if auth.order > self.logout => Some(auth),
            None if self.logout.is_none() => self.legacy,
            _ => None,
        }
    }

    pub fn supplied(&self) -> bool {
        self.legacy.is_some() || !self.ordered.is_empty()
    }
}

fn parse_order(suffix: &str) -> Result<Uuid, InvalidCookie> {
    let order = Uuid::parse_str(suffix).map_err(|_| InvalidCookie)?;
    if order.get_version_num() != 7
        || order
            .as_hyphenated()
            .encode_lower(&mut Uuid::encode_buffer())
            != suffix
    {
        return Err(InvalidCookie);
    }
    Ok(order)
}

impl std::fmt::Debug for Credential<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credential")
            .field("name", &self.name)
            .field("order", &self.order)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cookie_order_is_independent_of_header_order_and_logout_fences_old_auth()
    -> Result<(), InvalidCookie> {
        let token = "a".repeat(64);
        let orders: [Uuid; 3] = [Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7()];
        let [first, second, third] = orders;
        let names = [
            format!("{AUTH}{first}"),
            format!("{AUTH}{second}"),
            format!("{GUEST}{third}"),
            format!("{LOGOUT}{first}"),
        ];
        for ordered in [
            names.iter().collect::<Vec<_>>(),
            names.iter().rev().collect(),
        ] {
            let parsed = Cookies::parse(ordered.into_iter().map(|name| {
                let value = if name.starts_with(LOGOUT) {
                    "1"
                } else {
                    &token
                };
                (name.as_str(), value)
            }))?;
            assert_eq!(parsed.authenticated().and_then(|c| c.order), Some(second));
            assert_eq!(parsed.guest.and_then(|c| c.order), Some(third));
        }
        let barrier = format!("{LOGOUT}{second}");
        assert!(
            Cookies::parse([(names[1].as_str(), token.as_str()), (&barrier, "1")].into_iter())?
                .authenticated()
                .is_none()
        );
        assert!(Cookies::parse([(names[1].as_str(), token.as_str()); 2].into_iter()).is_err());
        Ok(())
    }
}
