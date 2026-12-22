use super::*;

#[derive(Deserialize)]
struct Vectors {
    schema: String,
    naming_policy_revision: u16,
    vectors: Vec<Vector>,
}

#[derive(Deserialize)]
struct Vector {
    name: String,
    result: String,
}

#[test]
fn shared_vectors_hold() -> Result<(), serde_json::Error> {
    let file: Vectors = serde_json::from_str(include_str!("vectors.json"))?;
    assert_eq!(file.schema, "oteryn.character-name-policy-vectors.v1");
    assert_eq!(file.naming_policy_revision, 2);
    for wanted in ["allowed", "reserved", "blocked"] {
        assert!(
            file.vectors.iter().any(|v| v.result == wanted),
            "no {wanted} vector"
        );
    }
    for vector in file.vectors {
        let result = match check(&vector.name) {
            Ok(()) => "allowed",
            Err(Refusal::Reserved) => "reserved",
            Err(Refusal::Blocked) => "blocked",
        };
        assert_eq!(result, vector.result, "{}", vector.name);
    }
    Ok(())
}

#[test]
fn every_entry_is_lower_case_and_refuses_itself() -> Result<(), serde_json::Error> {
    let policy: Policy = serde_json::from_str(include_str!("policy.json"))?;
    assert_eq!(policy._schema, "oteryn.character-name-policy.v1");
    assert_eq!(policy._revision, 2);
    for entry in policy.blocked.anywhere.iter().chain(&policy.blocked.words) {
        assert!(entry.len() > 2 && entry.bytes().all(|b| b.is_ascii_lowercase()));
        assert_eq!(check(entry), Err(Refusal::Blocked), "{entry}");
        assert_eq!(check(&entry.to_ascii_uppercase()), Err(Refusal::Blocked));
    }
    for entry in policy
        .reserved
        .words
        .iter()
        .chain(&policy.reserved.prefixes)
    {
        assert!(entry.bytes().all(|b| b.is_ascii_lowercase()));
        assert_eq!(check(entry), Err(Refusal::Reserved), "{entry}");
    }
    Ok(())
}

#[test]
fn the_retired_product_name_stays_reserved() -> Result<(), std::str::Utf8Error> {
    let retired = std::str::from_utf8(&RETIRED)?;
    assert_eq!(check(retired), Err(Refusal::Reserved));
    assert_eq!(check(&format!("{retired}ian")), Err(Refusal::Reserved));
    Ok(())
}
