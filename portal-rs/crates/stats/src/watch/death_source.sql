SELECT least(m.complete_through, pw.watermark, f.complete_through) AS through,
       d.observed, CASE WHEN $6::boolean THEN d.deaths ELSE '[]'::jsonb END AS deaths,
       jsonb_build_array(m.authority, m.epoch::text, p.version::text,
                         f.source_authority, f.highest_epoch, $5::bigint) AS stamp
FROM public_projection_state e
JOIN public_deaths_v2_watermark m ON m.id=1 AND m.epoch=e.highest_epoch AND m.authority=$2
JOIN public_deaths_v2 d ON d.subject=$1::uuid::text AND d.epoch=m.epoch AND d.authority=m.authority
JOIN public_snapshots pw ON pw.family='character_profile' AND pw.subject='' AND pw.is_watermark
 AND pw.epoch=e.highest_epoch AND pw.payload->>'source_authority'=m.authority
JOIN public_snapshots p ON p.family=pw.family AND p.subject=d.subject AND NOT p.is_watermark
 AND p.epoch=pw.epoch AND p.payload->>'source_authority'=m.authority
JOIN account_character_feed f ON f.id=1 AND f.highest_epoch=f.watermark_epoch AND f.source_authority=$3
JOIN account_characters c ON c.character_id=$1 AND c.name=p.payload->'profile'->0->>'name'
 AND c.world_id::text=p.payload->'profile'->0->>'world_id'
JOIN accounts a ON a.id=c.account_id AND a.status='active' AND a.email_verified_at IS NOT NULL
JOIN account_character_snapshots s ON s.account_id=a.id AND NOT s.invalid
 AND s.projection_epoch=f.highest_epoch AND s.source_authority=f.source_authority
JOIN character_profiles pref ON pref.account_id=a.id AND pref.character_id=c.character_id
WHERE e.id=1 AND NOT a.character_profiles_hidden AND NOT pref.hidden AND pref.show_deaths
 AND jsonb_array_length(p.payload->'profile')=1
 AND p.watermark<=pw.watermark AND s.source_observed_at<=f.complete_through
 AND least(m.complete_through, pw.watermark, f.complete_through) >= $4::bigint - 29
 AND greatest(m.complete_through, pw.watermark, f.complete_through) <= $4::bigint + 1
 AND NOT public_projection_conflicted('character_deaths')
 AND NOT public_projection_conflicted('character_profile')
 AND NOT EXISTS (
     SELECT FROM account_characters other JOIN accounts holder ON holder.id=other.account_id
     WHERE other.character_id=c.character_id AND holder.status='active' AND other.account_id<>a.id
 )
 AND NOT EXISTS (
     SELECT FROM character_commands t
     WHERE t.account_id=a.id AND t.command='TransferCharacterOwnership' AND t.state='TERMINAL'
       AND t.receipt_json::jsonb->>'character_id'=c.character_id::text
       AND t.receipt_json::jsonb->>'outcome'='COMMITTED'
       AND ((t.receipt_json::jsonb->>'projection_epoch')::numeric,
            (t.receipt_json::jsonb->>'from_projection_revision')::numeric)
           > (s.projection_epoch::numeric,s.projection_revision::numeric)
 )
LIMIT 1
