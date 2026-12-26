SELECT s.amount
FROM bazaar_character_sale_facts f
JOIN bazaar_history_settled s ON s.id = f.listing_id
WHERE f.world_id = $1 AND f.vocation = $2 AND f.level BETWEEN $3 AND $4
  AND s.currency = $5 AND s.kind = 'character' AND s.form = 'auction' AND s.amount > 0
  AND s.completed_at >= $6 AND s.completed_at < $7
  AND NOT EXISTS (SELECT 1 FROM bazaar_moderation_holds m WHERE m.listing_id = s.id)
  AND NOT EXISTS (SELECT 1 FROM bazaar_authority_assets a
                  WHERE a.listing_id = s.id AND a.refusal_code IS NOT NULL)
