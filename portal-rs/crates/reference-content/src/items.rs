use roxmltree::{Document, Node, ParsingOptions};
use serde::Serialize;

use crate::ExtractError;

const MAX_XML_NODES: u32 = 500_000;
const MAX_XML_DEPTH: usize = 16;
const MAX_FACTS: usize = 65_536;
const MAX_NUMBER_BYTES: usize = 11;

#[derive(Clone, Copy, Debug, Default, Serialize)]
struct ItemAttributes {
    #[serde(skip_serializing_if = "Option::is_none")]
    weight: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    armor: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    defense: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    attack: Option<i32>,
}

#[derive(Debug, Serialize)]
pub(super) struct ItemFact {
    source_local_key: u32,
    source_path_index: u8,
    #[serde(flatten)]
    attributes: ItemAttributes,
}

pub(super) fn normalize(xml: &[u8]) -> Result<Vec<ItemFact>, ExtractError> {
    let xml = std::str::from_utf8(xml).map_err(|_| ExtractError::InvalidItems)?;
    let document = Document::parse_with_options(
        xml,
        ParsingOptions {
            nodes_limit: MAX_XML_NODES,
            ..ParsingOptions::default()
        },
    )
    .map_err(|error| match error {
        roxmltree::Error::NodesLimitReached => ExtractError::ItemLimit,
        _ => ExtractError::InvalidItems,
    })?;

    let root = document.root_element();
    if !is_element(root, "items") {
        return Err(ExtractError::InvalidItems);
    }
    if root
        .descendants()
        .any(|node| node.ancestors().take(MAX_XML_DEPTH + 1).count() > MAX_XML_DEPTH)
    {
        return Err(ExtractError::ItemLimit);
    }

    let mut facts = Vec::new();
    for item in root.children().filter(is_content) {
        if !is_element(item, "item") {
            return Err(ExtractError::InvalidItems);
        }
        let (first, last) = item_ids(item)?;
        let count = u64::from(last) - u64::from(first) + 1;
        if count > (MAX_FACTS - facts.len()) as u64 {
            return Err(ExtractError::ItemLimit);
        }
        let attributes = attributes(item)?;
        facts.extend((first..=last).map(|id| ItemFact {
            source_local_key: id,
            source_path_index: 0,
            attributes,
        }));
    }
    if facts.is_empty() {
        return Err(ExtractError::InvalidItems);
    }
    facts.sort_unstable_by_key(|fact| fact.source_local_key);
    if facts
        .windows(2)
        .any(|pair| pair[0].source_local_key == pair[1].source_local_key)
    {
        return Err(ExtractError::ConflictingItems);
    }
    Ok(facts)
}

fn is_element(node: Node<'_, '_>, name: &str) -> bool {
    node.is_element() && node.has_tag_name(name) && node.tag_name().namespace().is_none()
}

fn is_content(node: &Node<'_, '_>) -> bool {
    node.is_element() || (node.is_text() && node.text().is_some_and(|text| !text.trim().is_empty()))
}

fn item_ids(item: Node<'_, '_>) -> Result<(u32, u32), ExtractError> {
    let (first, last) = match (
        item.attribute("id"),
        item.attribute("fromid"),
        item.attribute("toid"),
    ) {
        (Some(id), None, None) => {
            let id = number(id, false)?;
            (id, id)
        }
        (None, Some(from), Some(to)) => (number(from, false)?, number(to, false)?),
        _ => return Err(ExtractError::InvalidItems),
    };
    if first == 0 || first > last {
        return Err(ExtractError::InvalidItems);
    }
    Ok((first, last))
}

fn attributes(item: Node<'_, '_>) -> Result<ItemAttributes, ExtractError> {
    let mut attributes = ItemAttributes::default();
    for attribute in item.children().filter(is_content) {
        if !is_element(attribute, "attribute") {
            return Err(ExtractError::InvalidItems);
        }
        match attribute.attribute("key") {
            Some("weight") => read_attribute(attribute, &mut attributes.weight, false)?,
            Some("armor") => read_attribute(attribute, &mut attributes.armor, true)?,
            Some("defense") => read_attribute(attribute, &mut attributes.defense, true)?,
            Some("attack") => read_attribute(attribute, &mut attributes.attack, true)?,
            Some(_) => {} // Leave unselected source material out of the snapshot.
            None => return Err(ExtractError::InvalidItems),
        }
    }
    Ok(attributes)
}

fn read_attribute<T: std::str::FromStr>(
    attribute: Node<'_, '_>,
    field: &mut Option<T>,
    signed: bool,
) -> Result<(), ExtractError> {
    if field.is_some() || attribute.children().any(|node| is_content(&node)) {
        return Err(ExtractError::InvalidItems);
    }
    let value = attribute
        .attribute("value")
        .ok_or(ExtractError::InvalidItems)?;
    *field = Some(number(value, signed)?);
    Ok(())
}

fn number<T: std::str::FromStr>(value: &str, signed: bool) -> Result<T, ExtractError> {
    let digits = if signed {
        value.strip_prefix('-').unwrap_or(value)
    } else {
        value
    };
    if value.len() > MAX_NUMBER_BYTES
        || digits.is_empty()
        || !digits.bytes().all(|byte| byte.is_ascii_digit())
    {
        return Err(ExtractError::InvalidItems);
    }
    value.parse().map_err(|_| ExtractError::InvalidItems)
}
