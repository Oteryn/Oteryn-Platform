use super::*;

#[test]
fn adm3_analytics_volume_counts_accepted_envelopes_without_payloads() {
    let bytes = include_bytes!("../../tests/fixtures/admin_analytics/economy/market.json");
    let accepted = accepted_volume(&Ok("accepted"), bytes.len());
    assert_eq!(accepted, Some((1, bytes.len())));
    assert_eq!(accepted_volume(&Ok("superseded"), bytes.len()), None);
    assert_eq!(
        accepted_volume(&Err(store::Error::Conflict), bytes.len()),
        None
    );
    assert_eq!(
        accepted_volume(&Err(store::Error::Unavailable), bytes.len()),
        None
    );
}
