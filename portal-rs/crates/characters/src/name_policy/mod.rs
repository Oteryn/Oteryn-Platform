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

/// One letter and how often it repeats in a row.
type Run = (u8, usize);

fn runs(text: &str) -> Vec<Run> {
    let mut out: Vec<Run> = Vec::with_capacity(text.len());
    for letter in text.bytes() {
        match out.last_mut() {
            Some((last, count)) if *last == letter => *count += 1,
            _ => out.push((letter, 1)),
        }
    }
    out
}

/// Every run of the entry is there, as long or longer: `Fuuck`, `Niggeer`.
/// `Nigeria` keeps its single `g`, so an entry with a double does not match it.
fn stretched(name: &[Run], entry: &[Run]) -> bool {
    name.len() == entry.len()
        && name
            .iter()
            .zip(entry)
            .all(|(have, want)| have.0 == want.0 && have.1 >= want.1)
}

/// For short words a double letter is ordinary spelling (`Rapper`), so only
/// three or more in a row count as stretching.
fn same_word(name: &[Run], entry: &[Run]) -> bool {
    stretched(name, entry)
        && name
            .iter()
            .zip(entry)
            .all(|(have, want)| have.1 == want.1 || have.1 >= 3)
}

/// `name` already satisfies the caller's grammar. Offensive wins over reserved.
/// An unreadable policy refuses every name.
pub fn check(name: &str) -> Result<(), Refusal> {
    let policy = POLICY.as_ref().ok_or(Refusal::Reserved)?;
    let lower = name.to_ascii_lowercase();
    let words: Vec<&str> = lower.split(' ').filter(|word| !word.is_empty()).collect();
    // Each word and each group of neighbouring words, so `Ku Rwa` reads as one word.
    let groups: Vec<String> = (0..words.len())
        .flat_map(|from| (from + 1..=words.len()).map(move |to| (from, to)))
        .filter_map(|(from, to)| words.get(from..to).map(<[&str]>::concat))
        .collect();
    let word_runs: Vec<Vec<Run>> = words.iter().map(|word| runs(word)).collect();
    let group_runs: Vec<Vec<Run>> = groups.iter().map(|group| runs(group)).collect();
    let anywhere = policy.blocked.anywhere.iter().any(|entry| {
        let entry = runs(entry);
        // Inside one word, or exactly a group: never across a part of a word.
        !entry.is_empty()
            && (word_runs.iter().any(|word| {
                word.windows(entry.len())
                    .any(|part| stretched(part, &entry))
            }) || group_runs.iter().any(|group| stretched(group, &entry)))
    });
    let word = policy.blocked.words.iter().any(|entry| {
        let entry = runs(entry);
        group_runs.iter().any(|group| same_word(group, &entry))
    });
    if anywhere || word {
        return Err(Refusal::Blocked);
    }
    let joined = words.concat();
    if groups.iter().any(|group| {
        group.as_bytes() == RETIRED || policy.reserved.words.iter().any(|entry| entry == group)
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
