//! Platform naming policy, matching the existing account form. Game decides uniqueness.
use crate::name_policy::{self, Refusal};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NameError {
    Invalid,
    Reserved,
    Blocked,
}

/// The grammar and the word check, for a new name.
pub fn canonicalize(raw: &str) -> Result<String, NameError> {
    let name = normalize(raw)?;
    allowed(&name)?;
    Ok(name)
}

/// The word check alone. A replay of an accepted request skips it.
pub fn allowed(name: &str) -> Result<(), NameError> {
    name_policy::check(name).map_err(|refusal| match refusal {
        Refusal::Reserved => NameError::Reserved,
        Refusal::Blocked => NameError::Blocked,
    })
}

/// The grammar alone: one spelling for equal names.
pub fn normalize(raw: &str) -> Result<String, NameError> {
    if raw.is_empty()
        || raw.len() > 255
        || !raw.bytes().all(|b| b.is_ascii_alphabetic() || b == b' ')
    {
        return Err(NameError::Invalid);
    }
    let words: Vec<_> = raw.split(' ').filter(|w| !w.is_empty()).collect();
    if words.is_empty() || words.len() > 3 || words.iter().any(|w| !(2..=15).contains(&w.len())) {
        return Err(NameError::Invalid);
    }
    let lower = words.join(" ").to_ascii_lowercase();
    if !(3..=29).contains(&lower.len()) {
        return Err(NameError::Invalid);
    }
    Ok(words
        .iter()
        .map(|w| {
            let mut word = w.to_ascii_lowercase();
            word[..1].make_ascii_uppercase();
            word
        })
        .collect::<Vec<_>>()
        .join(" "))
}

/// Suggestions are candidates, never a promise of availability or a reservation.
pub fn suggestion() -> String {
    let bytes = uuid::Uuid::now_v7().into_bytes();
    let first = [
        "Ald", "Bel", "Cor", "Del", "Eld", "Fen", "Gal", "Hal", "Ith", "Kel", "Lor", "Mel", "Nor",
        "Or", "Ral", "Syl",
    ];
    let last = [
        "arin", "eron", "ion", "ora", "wyn", "oria", "adan", "eris", "ira", "anor", "eth", "ora",
        "ian", "ara", "orin", "una",
    ];
    format!(
        "{}{}",
        first[usize::from(bytes[14] % 16)],
        last[usize::from(bytes[15] % 16)]
    )
}
