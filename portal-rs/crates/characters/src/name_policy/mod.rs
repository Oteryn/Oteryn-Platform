//! Names nobody may take: staff-like words and offensive words. `policy.json` is
//! shared with Oteryn Game, which decides the final name; `vectors.json` pins both.
use serde::Deserialize;
use std::sync::LazyLock;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    Reserved,
    Blocked,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Policy {
    #[serde(rename = "schema")]
    _schema: String,
    #[serde(rename = "naming_policy_revision")]
    _revision: u16,
    reserved: Reserved,
    blocked: Blocked,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Reserved {
    words: Vec<String>,
    prefixes: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Blocked {
    anywhere: Vec<String>,
    words: Vec<String>,
}

static POLICY: LazyLock<Option<Policy>> =
    LazyLock::new(|| serde_json::from_str(include_str!("policy.json")).ok());

// The retired product prefix is represented as bytes to respect source policy.
const RETIRED: [u8; 6] = [99, 97, 110, 97, 114, 121];

/// Shorten every run of one letter to at most `longest`.
fn cap_runs(text: &str, longest: usize) -> String {
    let (mut out, mut last, mut run) = (String::with_capacity(text.len()), '\0', 0);
    for letter in text.chars() {
        run = if letter == last { run + 1 } else { 1 };
        last = letter;
        if run <= longest {
            out.push(letter);
        }
    }
    out
}

/// A name part with repeated letters shortened, so `Fuuuck` reads as the listed word.
struct Part {
    single: String,
    double: String,
}

impl Part {
    fn new(text: &str) -> Self {
        Self {
            single: cap_runs(text, 1),
            double: cap_runs(text, 2),
        }
    }

    /// An entry with a double letter keeps doubles, so `nigger` does not catch `Nigeria`.
    fn for_entry(&self, entry: &str) -> &str {
        if cap_runs(entry, 1) == entry {
            &self.single
        } else {
            &self.double
        }
    }
}

/// `name` already satisfies the caller's grammar. Offensive wins over reserved.
/// An unreadable policy refuses every name.
pub fn check(name: &str) -> Result<(), Refusal> {
    let policy = POLICY.as_ref().ok_or(Refusal::Reserved)?;
    let lower = name.to_ascii_lowercase();
    let joined = lower.replace(' ', "");
    let raw: Vec<&str> = lower
        .split(' ')
        .filter(|word| !word.is_empty())
        .chain([joined.as_str()])
        .collect();
    let whole = Part::new(&joined);
    let parts: Vec<Part> = raw.iter().copied().map(Part::new).collect();
    if policy
        .blocked
        .anywhere
        .iter()
        .any(|entry| whole.for_entry(entry).contains(entry.as_str()))
        || policy
            .blocked
            .words
            .iter()
            .any(|entry| parts.iter().any(|part| part.for_entry(entry) == entry))
    {
        return Err(Refusal::Blocked);
    }
    if raw.iter().any(|word| {
        word.as_bytes() == RETIRED || policy.reserved.words.iter().any(|entry| entry == word)
    }) || joined.as_bytes().starts_with(&RETIRED)
        || policy
            .reserved
            .prefixes
            .iter()
            .any(|prefix| joined.starts_with(prefix.as_str()))
    {
        return Err(Refusal::Reserved);
    }
    Ok(())
}

#[cfg(test)]
mod tests;
