use crate::{Error, Refusal};
use oteryn_internal_api::{
    canonical::{self, Value},
    coins_v2::{object, text},
};
use uuid::Uuid;

pub(super) fn members<'a, const N: usize>(
    value: &'a Value,
    names: [&str; N],
) -> Result<[&'a Value; N], Error> {
    let Value::Object(fields) = value else {
        return Err(Refusal::InvalidIdentifier.into());
    };
    if fields.iter().map(|(name, _)| name.as_str()).ne(names) {
        return Err(Refusal::InvalidIdentifier.into());
    }
    Ok(std::array::from_fn(|index| &fields[index].1))
}

pub(super) fn string(value: &Value) -> Result<&str, Error> {
    match value {
        Value::String(value) => Ok(value),
        _ => Err(Refusal::InvalidIdentifier.into()),
    }
}

pub(super) fn id(value: &Value, key: bool) -> Result<Uuid, Error> {
    let raw = string(value)?;
    let id = Uuid::parse_str(raw).map_err(|_| Refusal::InvalidIdentifier)?;
    if id.is_nil()
        || id.to_string() != raw
        || (key && (id.get_version_num() != 7 || id.get_variant() != uuid::Variant::RFC4122))
    {
        return Err(Refusal::InvalidIdentifier.into());
    }
    Ok(id)
}

pub(super) fn unsigned<T: std::str::FromStr + ToString>(raw: &str) -> Result<T, Error> {
    let number: T = raw.parse().map_err(|_| Refusal::InvalidAmount)?;
    if raw.starts_with('-') || number.to_string() != raw {
        return Err(Refusal::InvalidAmount.into());
    }
    Ok(number)
}

pub(super) fn generation(raw: &str) -> Result<String, Error> {
    let generation = unsigned::<u64>(raw)?;
    if generation == 0 {
        return Err(Refusal::InvalidIdentifier.into());
    }
    Ok(format!("{generation:020}"))
}

fn actor(value: &Value) -> Result<&str, Error> {
    let id = string(value)?;
    if id.is_empty()
        || id.len() > 128
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
    {
        return Err(Refusal::InvalidIdentifier.into());
    }
    Ok(id)
}

pub(super) fn digest(value: &Value) -> Result<&str, Error> {
    let digest = string(value)?;
    if digest.len() != 64
        || !digest
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(Refusal::InvalidIdentifier.into());
    }
    Ok(digest)
}

pub(super) fn encoded(value: &Value) -> Result<Vec<u8>, Error> {
    canonical::encode(value).map_err(|_| Refusal::InvalidIdentifier.into())
}

pub(super) fn decoded(bytes: &[u8]) -> Result<Value, Error> {
    canonical::decode(bytes, 8192, 4).map_err(|_| Refusal::MarketEvidenceIncomplete.into())
}

pub(super) struct Intent<'a> {
    pub key: Uuid,
    pub authority: &'a str,
    pub world: &'a str,
    pub generation: String,
    pub seller: Uuid,
    pub buyer: Uuid,
    pub offer: Uuid,
    pub reservation: Uuid,
    pub parent: Option<Uuid>,
    pub coins: i64,
    pub price: i64,
}

impl<'a> Intent<'a> {
    pub fn decode(value: &'a Value) -> Result<Self, Error> {
        let [
            key,
            authority,
            world,
            requested_generation,
            seller,
            buyer,
            seller_actor,
            buyer_actor,
            offer,
            reservation,
            parent,
            quantity,
            price,
            gold,
            source,
            debit,
            credit,
            fees,
            improvement,
            hold_digest,
        ] = members(
            value,
            [
                "operation_id",
                "authority",
                "world",
                "generation",
                "seller_account_id",
                "buyer_account_id",
                "seller_actor_id",
                "buyer_actor_id",
                "offer_id",
                "reservation_id",
                "parent_take_id",
                "quantity",
                "price",
                "gold_amount",
                "hold_source",
                "gold_debit",
                "seller_gold_credit",
                "fees",
                "price_improvement",
                "hold_evidence_digest",
            ],
        )?;
        let key = id(key, true)?;
        let seller = id(seller, false)?;
        let buyer = id(buyer, false)?;
        let offer = id(offer, true)?;
        let reservation = id(reservation, true)?;
        let parent = if *parent == Value::Null {
            None
        } else {
            Some(id(parent, true)?)
        };
        let coins = unsigned::<i64>(string(quantity)?)?;
        let price = unsigned::<i64>(string(price)?)?;
        let gold = unsigned::<i64>(string(gold)?)?;
        // Game owns the posting rules for fees and price improvement. Bind
        // each exact amount without deriving bank debits from Wallet prices.
        for amount in [debit, credit, fees, improvement] {
            unsigned::<i64>(string(amount)?)?;
        }
        digest(hold_digest)?;
        if seller == buyer
            || actor(seller_actor)? == actor(buyer_actor)?
            || key == reservation
            || key == offer
            || coins == 0
            || price == 0
            || coins.checked_mul(price) != Some(gold)
            || match (string(source)?, parent) {
                ("manual_buy", Some(parent)) => parent != reservation || offer == parent,
                ("take_escrow", None) => offer != reservation,
                ("standing_buy", None) => false,
                _ => true,
            }
        {
            return Err(Refusal::InvalidIdentifier.into());
        }
        Ok(Self {
            key,
            authority: string(authority)?,
            world: string(world)?,
            generation: generation(string(requested_generation)?)?,
            seller,
            buyer,
            offer,
            reservation,
            parent,
            coins,
            price,
        })
    }
}

pub(super) fn disposition(kind: &str, key: Uuid, generation: &str, intent_digest: &str) -> Value {
    object([
        ("result", text(kind)),
        ("operation_id", text(key)),
        ("generation", text(generation.trim_start_matches('0'))),
        ("intent_digest", text(intent_digest)),
    ])
}

pub(super) fn release(
    intent: &Intent<'_>,
    parent: Uuid,
    operation: Uuid,
    tombstone_digest: &str,
) -> Value {
    object([
        ("result", text("released")),
        ("operation_id", text(operation)),
        ("parent_take_id", text(parent)),
        ("child_settlement_id", text(intent.key)),
        ("reservation_id", text(intent.reservation)),
        ("seller_account_id", text(intent.seller)),
        ("quantity", text(intent.coins)),
        ("tombstone_digest", text(tombstone_digest)),
    ])
}

pub(super) fn reversal(
    intent: &Intent<'_>,
    operation: Uuid,
    generation: &str,
    platform_digest: &str,
    absence_digest: &str,
    restored_reservation: bool,
) -> Value {
    object([
        ("result", text("reversed")),
        ("operation_id", text(operation)),
        ("original_operation_id", text(intent.key)),
        ("generation", text(generation.trim_start_matches('0'))),
        ("reservation_id", text(intent.reservation)),
        ("quantity", text(intent.coins)),
        ("restored_reservation", Value::Bool(restored_reservation)),
        ("platform_receipt_digest", text(platform_digest)),
        ("gold_absence_digest", text(absence_digest)),
    ])
}

pub(super) fn decode_receipt(bytes: &[u8], kind: &str) -> Result<Value, Error> {
    let value = decoded(bytes)?;
    if encoded(&value)? != bytes || value.get("result").map(string).transpose()? != Some(kind) {
        return Err(Refusal::MarketEvidenceIncomplete.into());
    }
    match kind {
        "no_settlement" => {
            let [_, operation, requested_generation, intent] = members(
                &value,
                ["result", "operation_id", "generation", "intent_digest"],
            )?;
            id(operation, true)?;
            generation(string(requested_generation)?)?;
            digest(intent)?;
        }
        "released" => {
            let [
                _,
                operation,
                parent,
                child,
                reservation,
                seller,
                coins,
                tombstone,
            ] = members(
                &value,
                [
                    "result",
                    "operation_id",
                    "parent_take_id",
                    "child_settlement_id",
                    "reservation_id",
                    "seller_account_id",
                    "quantity",
                    "tombstone_digest",
                ],
            )?;
            let operation = id(operation, true)?;
            let parent = id(parent, true)?;
            let child = id(child, true)?;
            if parent != id(reservation, true)?
                || operation == child
                || operation == parent
                || child == parent
            {
                return Err(Refusal::MarketEvidenceIncomplete.into());
            }
            id(seller, false)?;
            if unsigned::<i64>(string(coins)?)? == 0 {
                return Err(Refusal::MarketEvidenceIncomplete.into());
            }
            digest(tombstone)?;
        }
        "reversed" => {
            let [
                _,
                operation,
                original,
                requested_generation,
                reservation,
                coins,
                restored,
                platform,
                absence,
            ] = members(
                &value,
                [
                    "result",
                    "operation_id",
                    "original_operation_id",
                    "generation",
                    "reservation_id",
                    "quantity",
                    "restored_reservation",
                    "platform_receipt_digest",
                    "gold_absence_digest",
                ],
            )?;
            if id(operation, true)? == id(original, true)?
                || unsigned::<i64>(string(coins)?)? == 0
                || !matches!(restored, Value::Bool(_))
            {
                return Err(Refusal::MarketEvidenceIncomplete.into());
            }
            generation(string(requested_generation)?)?;
            id(reservation, true)?;
            digest(platform)?;
            digest(absence)?;
        }
        _ => return Err(Refusal::MarketEvidenceIncomplete.into()),
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn market_disposition_receipt_codecs_match_canonical_fixtures()
    -> Result<(), Box<dyn std::error::Error>> {
        let parent = Uuid::parse_str("019a65f0-0000-7000-8000-000000000004")?;
        let child = Uuid::parse_str("019a65f0-0000-7000-8000-000000000005")?;
        let operation = Uuid::parse_str("019a65f0-0000-7000-8000-000000000006")?;
        let seller = Uuid::parse_str("019a65f0-0000-7000-8000-000000000001")?;
        let intent = Intent {
            key: child,
            authority: "game",
            world: "world",
            generation: generation("1")?,
            seller,
            buyer: Uuid::parse_str("019a65f0-0000-7000-8000-000000000002")?,
            offer: Uuid::parse_str("019a65f0-0000-7000-8000-000000000003")?,
            reservation: parent,
            parent: Some(parent),
            coins: 2,
            price: 15,
        };
        let a = "a".repeat(64);
        let tombstone_digest = "2e37b0c543f388875ca42fb42c07fe70feff166bf8597acbbb3077f92ee241cf";
        let c = "c".repeat(64);
        for (kind, value, fixture) in [
            (
                "no_settlement",
                disposition("no_settlement", child, "2", &a),
                &include_bytes!(
                    "../../../../../docs/contracts/fixtures/coins-v2/market-no-settlement.json"
                )[..],
            ),
            (
                "released",
                release(&intent, parent, operation, tombstone_digest),
                &include_bytes!(
                    "../../../../../docs/contracts/fixtures/coins-v2/market-release.json"
                )[..],
            ),
            (
                "reversed",
                reversal(&intent, operation, "2", &a, &c, true),
                &include_bytes!(
                    "../../../../../docs/contracts/fixtures/coins-v2/market-reversal.json"
                )[..],
            ),
        ] {
            assert_eq!(encoded(&value)?, fixture);
            assert_eq!(decode_receipt(fixture, kind)?, value);
            assert!(decode_receipt(fixture, "wrong").is_err());
            let mut noncanonical = fixture.to_vec();
            noncanonical.push(b'\n');
            assert!(decode_receipt(&noncanonical, kind).is_err());
        }
        Ok(())
    }
}
